// Offline acceptance fixture; not a publisher, installer, or runtime updater.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import { SourceTextModule, SyntheticModule, createContext } from "node:vm";

const repository = "DenisZheng/NexaTerm";
const previewId = "com.nexaterm.native.preview";
const tauriId = "com.nexaterm.app";
const tauriFeed = `https://github.com/${repository}/releases/latest/download/latest.json`;
const windowsAsset = "NexaTerm-native-preview-windows-x64-unsigned.zip";

// The proposed native boundary: no release today; any future preview must
// be separately authorized. This models policy; it never invokes GitHub.
function assertPreviewBoundary(candidate) {
  assert.equal(candidate.application, previewId);
  assert.equal(candidate.updateEndpoint, null);
  assert.equal(candidate.makeLatest, false);
  assert(Array.isArray(candidate.assets) && candidate.assets.length > 0);
  assert(candidate.assets.every((name) =>
    /^NexaTerm-native-preview-(?:windows-x64|macos-arm64|linux-x64)-unsigned\.zip$/.test(name)));
  if (candidate.kind === "artifact") {
    assert.equal(candidate.publish, false);
    assert.equal(candidate.tag, null);
  } else {
    assert.equal(candidate.kind, "release");
    assert.equal(candidate.publish, true);
    assert.equal(candidate.prerelease, true);
    assert.match(candidate.tag, /^native-preview-[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?$/);
  }
}

const stable = Object.freeze({ family: "tauri", latest: true, manifest: "tauri-manifest-sentinel" });
const artifact = Object.freeze({
  kind: "artifact", application: previewId, updateEndpoint: null,
  publish: false, makeLatest: false, tag: null, assets: [windowsAsset],
});
const release = Object.freeze({
  ...artifact, kind: "release", publish: true, prerelease: true, tag: "native-preview-0.1.0",
});

test("native preview cannot promote or replace the fixture Tauri Latest pointer", () => {
  // No real GitHub selection is simulated; the existing pointer is an invariant.
  const applyCandidate = (pointer, candidate) => {
    assertPreviewBoundary(candidate);
    return pointer;
  };
  assert.equal(applyCandidate(stable, artifact), stable);
  assert.equal(applyCandidate(stable, release), stable);
  assert.equal(applyCandidate(undefined, release), undefined);
  for (const invalid of [
    { ...release, makeLatest: true },
    { ...release, prerelease: false },
    { ...release, tag: "v1.1.0" },
    { ...release, assets: ["latest.json"] },
    { ...release, assets: [windowsAsset, "LATEST.JSON"] },
    { ...release, application: tauriId },
    { ...release, updateEndpoint: tauriFeed },
    { ...artifact, publish: true },
    { ...artifact, tag: "native-preview-0.1.0" },
  ]) {
    assert.throws(() => applyCandidate(stable, invalid));
  }
});

// The input is the *resolved* physical identity of each mock path, not an
// implementation of filesystem canonicalization. Missing identities fail closed.
function checkDisjointRoots(roots, identities, isWindows) {
  const resolved = roots.map((root) => {
    const identity = identities.get(root);
    assert(typeof identity === "string" && identity.startsWith("/"));
    const key = path.posix.normalize(identity).replace(/\/$/, "") || "/";
    return isWindows ? key.toLowerCase() : key;
  });
  const overlaps = (a, b) => a === "/" || b === "/" || a === b || a.startsWith(b + "/") || b.startsWith(a + "/");
  for (let i = 0; i < resolved.length; i++) {
    for (let j = i + 1; j < resolved.length; j++) {
      assert(!overlaps(resolved[i], resolved[j]), "overlapping roots");
    }
  }
}

for (const [os, tauriData, nativeData] of [
  ["win", "/mock/Roaming/com.nexaterm.app", "/mock/Local"],
  ["mac", "/mock/Library/Application Support/com.nexaterm.app", "/mock/Library/Application Support"],
  ["linux", "/mock/share/com.nexaterm.app", "/mock/share"],
]) {
  test(`${os}: fixture install, override, alias and uninstall isolation`, () => {
    // Include actual configured override as well as default and portable roots.
    const tauri = [tauriData, "/mock/tauri-installed", "/mock/tauri-portable", "/mock/custom-tauri-data"];
    const native = [nativeData + "/NexaTermNativePreview", nativeData + "/NexaTermNativeVault", "/mock/native-preview"];
    const identities = new Map([...tauri, ...native].map((p) => [p, p]));
    checkDisjointRoots([...tauri, ...native], identities, os === "win");
    for (const target of [
      tauri[0], tauri[1], tauri[2] + "/data", tauri[3],
      native[0], "/mock", "/", tauri[0] + "/",
      ...(os === "win" ? [tauri[0].toUpperCase()] : []),
    ]) {
      const alias = "/mock/native-alias";
      assert.throws(() => checkDisjointRoots([...tauri, ...native, alias],
        new Map([...identities, [alias, target]]), os === "win"));
    }
    assert.throws(() => checkDisjointRoots([...tauri, ...native, "/mock/unresolved"], identities, os === "win"));
    const disk = new Map(tauri.map((p) => [p + "/sentinel", "tauri-only"]));
    const before = [...disk];
    for (const p of native) disk.set(p + "/sentinel", "native-only");
    // Future uninstall removes native program files only, preserves user data and vault.
    disk.delete(native[2] + "/sentinel");
    assert.deepEqual([...disk].filter(([key]) => tauri.some((p) => key.startsWith(p + "/"))), before);
    assert.equal(disk.get(native[0] + "/sentinel"), "native-only");
    assert.equal(disk.get(native[1] + "/sentinel"), "native-only");
  });
}

// Run the actual repository scripts under a synthetic VM module linker.
// No writable filesystem, network, process argv, or real signature bytes.
async function loadScript(name, files = new Map()) {
  const source = await readFile(new URL("../../scripts/" + name, import.meta.url), "utf8");
  const context = createContext({});
  const makeSynthetic = (values) => new SyntheticModule(Object.keys(values), function () {
    for (const [name, value] of Object.entries(values)) this.setExport(name, value);
  }, { context });
  const modules = new Map([
    ["node:fs/promises", makeSynthetic({
      readdir: async (dir) => [...files.keys()].filter((key) => key.startsWith(dir + "/")).map((key) => key.slice(dir.length + 1)),
      readFile: async (key) => { assert(files.has(key), "missing fixture file"); return files.get(key); },
      writeFile: async (key, value) => { files.set(key, value); },
    })],
    ["node:fs", makeSynthetic({
      appendFileSync: () => { throw Error("unexpected real write"); },
      readFileSync: () => { throw Error("unexpected real read"); },
    })],
    ["node:path", makeSynthetic({ default: path.posix })],
    ["node:process", makeSynthetic({ default: { argv: [] } })],
    ["node:url", makeSynthetic({ pathToFileURL: () => { throw Error("unexpected CLI"); } })],
  ]);
  // release-policy.mjs uses global process; argv remains empty in both scripts.
  context.process = { argv: [] };
  const script = new SourceTextModule(source, { context, identifier: name });
  await script.link((specifier) => {
    assert(modules.has(specifier), "unexpected import: " + specifier);
    return modules.get(specifier);
  });
  await script.evaluate();
  return script.namespace;
}

test("Tauri exact release policy rejects the native tag and keeps manual branch unpublished", async () => {
  const { releasePolicy } = await loadScript("release-policy.mjs");
  const args = (ref, version, eventName = "push") => ({
    ref, eventName, versions: { package: version, tauri: version, cargo: version },
  });
  const stableResult = releasePolicy(args("refs/tags/v1.1.0", "1.1.0"));
  assert(stableResult.publish && !stableResult.prerelease);
  assert.equal(stableResult.makeLatest, "legacy");
  const rc = releasePolicy(args("refs/tags/v1.1.0-rc.2", "1.1.0-rc.2"));
  assert(rc.publish && rc.prerelease && rc.draft);
  assert.equal(rc.makeLatest, "false");
  assert.equal(releasePolicy(args("refs/heads/feat/native-gpui", "1.1.0", "workflow_dispatch")).publish, false);
  assert.throws(() => releasePolicy(args("refs/tags/native-preview-0.1.0", "1.1.0")));
});

test("actual Tauri manifest generator offers exactly the three intended updater targets", async () => {
  const target = ["NexaTerm-windows-x64.exe", "NexaTerm-macos-arm64.app.tar.gz", "NexaTerm-linux-x64.AppImage"];
  const manual = ["NexaTerm-portable-windows-x64.zip", "NexaTerm-linux-x64.deb", "NexaTerm-linux-x64.rpm", "NexaTerm-macos-arm64.dmg"];
  const files = new Map([...target, ...manual].flatMap((file) => [
    ["fixture/" + file, "fake asset"], ["fixture/" + file + ".sig", "fake signature"],
  ]));
  const { generateLatestJson } = await loadScript("generate-latest-json.mjs", files);
  const settings = {
    assetsDir: "fixture", repository, tag: "v1.1.0", version: "1.1.0",
    now: new Date("2026-01-01T00:00:00Z"),
  };
  const manifest = JSON.parse(files.get(await generateLatestJson(settings)));
  const keys = ["windows-x86_64", "darwin-aarch64", "linux-x86_64"];
  assert.deepEqual(Object.keys(manifest.platforms), keys);
  for (let i = 0; i < keys.length; i++) {
    assert.equal(manifest.platforms[keys[i]].url,
      `https://github.com/${repository}/releases/download/v1.1.0/${target[i]}`);
  }
  // Deliberate suffix collision: never feed a native artifact into the generator.
  files.set("fixture/native-windows-x64.exe", "collision");
  await assert.rejects(() => generateLatestJson(settings));
  files.delete("fixture/native-windows-x64.exe");
  files.delete("fixture/" + target[0] + ".sig");
  await assert.rejects(() => generateLatestJson(settings));
  files.set("fixture/" + target[0] + ".sig", "");
  await assert.rejects(() => generateLatestJson(settings));
});
