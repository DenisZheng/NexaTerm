#!/usr/bin/env node
import { readFileSync } from "node:fs";

const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
const tauri = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
const en = JSON.parse(readFileSync(new URL("../src/shared/i18n/locales/en.json", import.meta.url), "utf8"));
const zh = JSON.parse(readFileSync(new URL("../src/shared/i18n/locales/zh-CN.json", import.meta.url), "utf8"));
const release = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
const buildPlatform = readFileSync(new URL("../scripts/build-platform.mjs", import.meta.url), "utf8");
const buildRs = readFileSync(new URL("../src-tauri/build.rs", import.meta.url), "utf8");
const prepareSidecar = readFileSync(new URL("../scripts/prepare-mcp-sidecar.mjs", import.meta.url), "utf8");
const mcp = readFileSync(new URL("../src-tauri/src/mcp.rs", import.meta.url), "utf8");
const appPaths = readFileSync(new URL("../src-tauri/src/app_paths.rs", import.meta.url), "utf8");
const sidecar = readFileSync(new URL("../src-tauri/src/bin/mxterm_mcp.rs", import.meta.url), "utf8");

function fail(message) {
  throw new Error(`WF-08C release surface: ${message}`);
}

function placeholders(value) {
  return [...String(value).matchAll(/\{([^}]+)\}/g)].map((match) => match[1]).sort();
}

const enKeys = Object.keys(en).sort();
const zhKeys = Object.keys(zh).sort();
if (enKeys.length === 0 || zhKeys.length === 0) fail("locale catalogs must not be empty");
if (JSON.stringify(enKeys) !== JSON.stringify(zhKeys)) {
  const missingZh = enKeys.filter((key) => !(key in zh));
  const missingEn = zhKeys.filter((key) => !(key in en));
  fail(`locale key mismatch; missing zh-CN=${missingZh.join(",")}; missing en=${missingEn.join(",")}`);
}
for (const key of enKeys) {
  const enPlaceholders = placeholders(en[key]);
  const zhPlaceholders = placeholders(zh[key]);
  if (JSON.stringify(enPlaceholders) !== JSON.stringify(zhPlaceholders)) {
    fail(`placeholder mismatch for ${key}: en=${enPlaceholders.join(",")} zh=${zhPlaceholders.join(",")}`);
  }
}

if (pkg.name !== "nexaterm") fail(`package name drifted: ${pkg.name}`);
if (tauri.productName !== "NexaTerm") fail(`Tauri productName drifted: ${tauri.productName}`);
if (tauri.identifier !== "com.nexaterm.app") fail(`bundle identifier drifted: ${tauri.identifier}`);
if (!Array.isArray(tauri?.bundle?.externalBin) ||
    !tauri.bundle.externalBin.includes("binaries/nexaterm-mcp")) {
  fail("externalBin must bundle nexaterm-mcp");
}
if (!String(tauri?.build?.beforeBuildCommand || "").includes("build:mcp-sidecar") ||
    !String(tauri?.build?.beforeDevCommand || "").includes("build:mcp-sidecar")) {
  fail("Tauri build/dev hooks must prepare the canonical MCP sidecar");
}
const updaterEndpoints = tauri?.plugins?.updater?.endpoints || [];
if (!updaterEndpoints.some((value) =>
  String(value).includes("github.com/DenisZheng/NexaTerm/releases/latest/download/latest.json")
)) {
  fail("updater endpoint must target DenisZheng/NexaTerm latest.json");
}
if (updaterEndpoints.some((value) => /syscryer\/mxterm/i.test(String(value)))) {
  fail("active updater endpoint must not target syscryer/mxterm");
}

for (const needle of [
  "DenisZheng/NexaTerm",
  "NexaTerm-portable",
  "NEXATERM_CREATE_UPDATER_ARTIFACTS",
]) {
  if (!release.includes(needle)) fail(`release workflow missing canonical surface: ${needle}`);
}
if (release.includes("MXTERM_CREATE_UPDATER_ARTIFACTS")) {
  fail("release workflow must advertise the NexaTerm updater-artifact env name");
}
if (!buildPlatform.includes('"NEXATERM_CREATE_UPDATER_ARTIFACTS"')) {
  fail("build-platform must use the canonical updater-artifact env");
}
if (!buildPlatform.includes('"MXTERM_CREATE_UPDATER_ARTIFACTS"')) {
  fail("build-platform must retain the legacy updater-artifact env as compatibility alias");
}

for (const needle of [
  'canonicalSidecarName = "nexaterm-mcp"',
  'legacyCargoBinName = "mxterm-mcp"',
  "TAURI_ENV_TARGET_TRIPLE",
  '"binaries"',
]) {
  if (!prepareSidecar.includes(needle)) {
    fail(`prepare-mcp-sidecar must emit canonical target-triple bundle: ${needle}`);
  }
}

for (const needle of [
  "ensure_external_bin_placeholder",
  'format!("nexaterm-mcp-{target}{extension}")',
  "tauri_build::build()",
]) {
  if (!buildRs.includes(needle)) {
    fail(`build.rs must keep cargo check/test compatible with externalBin: ${needle}`);
  }
}

for (const needle of [
  '"get_nexaterm_mcp_status"',
  '"get_mxterm_mcp_status"',
  '"Get NexaTerm MCP status."',
  '"List redacted saved NexaTerm connections."',
  '"NexaTerm MCP 尚未启用。"',
  '"MCP 工具只允许使用 NexaTerm 已保存的 connection_id。"',
  '"nexaterm-mcp.exe"',
  '"nexaterm-mcp"',
  '"mxterm-mcp.exe"',
  '"mxterm-mcp"',
  "legacy_sidecar_executable_name",
]) {
  if (!mcp.includes(needle)) fail(`MCP backend missing canonical/compatibility contract: ${needle}`);
}
for (const stale of [
  '"MXterm MCP 尚未启用。"',
  '"MCP 工具只允许使用 MXterm 已保存的 connection_id。"',
  '"无法定位 MXterm 数据目录。"',
  '"无法定位 MXterm MCP 可执行文件路径。"',
]) {
  if (mcp.includes(stale)) fail(`active user-facing MCP text still uses old brand: ${stale}`);
}

for (const needle of [
  '"serverInfo": { "name": "nexaterm-mcp"',
  '"x-nexaterm-mcp-token"',
  '"x-mxterm-mcp-token"',
  "X-NexaTerm-MCP-Token, X-MXterm-MCP-Token",
  '"get_nexaterm_mcp_status" | "get_mxterm_mcp_status"',
]) {
  if (!sidecar.includes(needle)) fail(`sidecar missing canonical/legacy protocol contract: ${needle}`);
}
if (sidecar.includes('"serverInfo": { "name": "mxterm-mcp"')) {
  fail("MCP serverInfo must use the NexaTerm identity");
}

if (!mcp.includes('const MCP_SIDECAR_PROCESS_NAMES: [&str; 2] = ["nexaterm-mcp.exe", "mxterm-mcp.exe"]')) {
  fail("Windows updater blocker must recognize canonical and legacy MCP process names");
}

// Portable data is rooted beside the executable only when the marker is present.
for (const needle of [
  'const PORTABLE_MARKER_FILE: &str = "portable.marker";',
  'const PORTABLE_DATA_DIRECTORY: &str = "data";',
  "portable_data_dir_for_executable",
  '"NEXATERM_DATA_DIR"',
  '"MXTERM_DATA_DIR"',
]) {
  if (!appPaths.includes(needle)) fail(`portable data resolver missing contract: ${needle}`);
}

// Windows portable ZIP 只允许显式 allowlist；Sidecar 使用 target-triple 文件，Tauri 的 ../ 资源按运行时规则放入 _up_。
for (const needle of [
  'if [ ! -f "$release_root/nexaterm.exe" ]; then',
  'windows_target="$(rustc -vV | sed -n \'s/^host: //p\')"',
  'sidecar_source="src-tauri/binaries/nexaterm-mcp-$windows_target.exe"',
  'cp "$sidecar_source" "$portable_root/nexaterm-mcp.exe"',
  'mkdir -p "$portable_root/_up_"',
  'for resource in LICENSE THIRD_PARTY_LICENSES.md; do',
  'cp "$resource" "$portable_root/_up_/$resource"',
  'cp "$resource" "$portable_root/$resource"',
  '> "$portable_root/portable.marker"',
  'nexaterm.exe nexaterm-mcp.exe _up_ \\',
  "-a -cf ../NexaTerm-portable-windows-x64.zip",
]) {
  if (!release.includes(needle)) fail(`portable ZIP allowlist drifted: ${needle}`);
}
if (!Array.isArray(tauri?.bundle?.resources) ||
    !tauri.bundle.resources.includes("../LICENSE") ||
    !tauri.bundle.resources.includes("../THIRD_PARTY_LICENSES.md")) {
  fail("Tauri resource config must keep the two files recreated under portable _up_");
}
if (release.includes('cp -R "$release_root/_up_" "$portable_root/_up_"')) {
  fail("portable ZIP must recreate Tauri _up_ resources from their configured source files");
}
if (release.includes("for required in nexaterm.exe nexaterm-mcp.exe; do")) {
  fail("portable ZIP must not look for a non-existent unsuffixed sidecar in target/release");
}
for (const forbidden of [
  "find src-tauri/target/release -mindepth 1 -maxdepth 1",
  "Compress-Archive",
]) {
  if (release.includes(forbidden)) fail(`portable ZIP must stay an explicit allowlist: ${forbidden}`);
}

console.log(
  `PASS  WF-08C release surface: ${enKeys.length} locale keys aligned; NexaTerm brand/update/MCP canonical surfaces locked`,
);
