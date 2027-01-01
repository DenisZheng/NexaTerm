# Native preview channel and side-by-side isolation acceptance

Current native CI creates a Windows unsigned Actions ZIP; Linux/macOS upload build evidence only. The preview has no installer, uninstaller, release publisher, or updater. Its app ID is `com.nexaterm.native.preview`; the normal profile/data and private vault roots are respectively `dirs::data_local_dir()/NexaTermNativePreview` and `dirs::data_local_dir()/NexaTermNativeVault`.

Tauri is `com.nexaterm.app`. The existing stable updater resolves the repository-wide `releases/latest/download/latest.json` with its own key. Native must not publish a replacement manifest, become Latest, use a Tauri version tag, share the Tauri updater endpoint/key, or advertise cross-family updates. The future native preview release concept in this fixture requires an explicit native-preview non-v tag, prerelease and make_latest=false, separately named unsigned assets, and disabled updater. The concept is not an authorization or implementation of a release workflow.

## Offline guard fixture

From repository root, with Node 24:

```sh
node --experimental-vm-modules --test native/tools/test_distribution_isolation.mjs
```

Network and real install paths are never touched. The release and uninstall policies are deliberately in-memory models of the design, not enforcement in production code. The Tauri generator and release policy are loaded directly from the repository and exercised in a VM with mocked filesystem and argv. The real generator's three targets are Windows setup EXE, Apple Silicon .app.tar.gz, and Linux x64 AppImage. Portable Windows ZIP, DEB/RPM, and DMG remain manual downloads. Mock signatures are not cryptographic evidence. The fixture tests a duplicate suffix candidate and missing/empty signature rejection; actual product family and signature verification are separate duties.

Mock identities represent already-resolved physical paths. A future implementation must resolve the actual Tauri default, portable, and configured data roots (`NEXATERM_DATA_DIR`, `MXTERM_DATA_DIR`), install roots, and native profile/vault/install roots; reject unresolved, equal, parent/child or aliased identities. Windows case aliases and synthetic junction/symlink identity alias are represented in the fixture, not real OS canonicalization. Native preview must preserve Tauri and its own data/vault on uninstall by default. The fixture validates sentinel preservation and model negative cases, not actual deletion safety.

## Before any authorized distribution

- Verify distinct package/upgrade/uninstall identities, executable paths and shortcut IDs on all target platforms; native app/data paths may not overlap actual Tauri aliases and overrides.
- Independently signed native packages and any future updater need separate channel and trust identity. No native release may hide Tauri Latest or present an accepted Tauri update; existing stable and no-stable cases must be separately checked.
- Test native install/update/rollback/uninstall beside older Tauri using disposable OS accounts, including failed/partial installs, symlink/junction aliases, Tauri portable and custom data, and before/after install/data/vault/shortcut hashes.
- Verify the actual three Tauri updater kinds separately from manual formats. Check package signatures, macOS Gatekeeper, binary identity, update trust and rollback; the current headless CI or these mocks do not certify those operations.
- Keep native preview default-off and independently authorized; do not modify existing workflows/releases or perform signing purchases based on this fixture.
