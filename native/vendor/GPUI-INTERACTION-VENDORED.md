# GPUI interaction invalidation seam (candidate; no native consumer)

The two directories next to this file are the original published crates
from the existing locked GPUI dependency graph, with reviewed additive
source patches. Their exact archive SHA-256 values match the previous Cargo
lock records:

| Published crate | Original archive SHA-256 |
| --- | --- |
| gpui-pre 0.3.16 | `1187be100b89c72fde97a3cff45523ea097e8bce74e798d9395f96fdda0ff01c` |
| gpui-component 0.13.0 | `e2e4f712c3556b092e2865b46ad21f24f991161420ecdba3ca86ad065c3e9406` |

The extracted two-crate archive baseline tree is
`7b4a3881bbebbde55d4c74c52b92cae0b9a96a08`. The seven-file additive
interaction seam produces tree `a05f5f82fb62219db3a5344e6cf6379e03924d71`
and source-patch SHA-256
`f83025d9c1d5df76200dd390a71748558e6948d4caa1a40dd4afe5cd4e8b9598`.
These tree IDs use the two original crate directories as the root.
A subsequent source-only patch (full repository tree
`72c2836fbfede10c4ca494784fb390f43811b566` to
`64e3d809628347519c10fcde6ac9de187bc70ea4`, excluding this record and manifest) has SHA-256
`47d7126c87bfca8957ea4f6206b8e6cf55b8340b58df0a485f414e4ac139f8cd`. It adds a separate explicit-owner
revocation observation, retaining the original conservative paint-sensitive
witness unchanged. Ordinary invalidation/repaint no longer retires the
new owner observation; every explicit ownership invalidation and terminal
retirement revokes both. Capture still requires a clean painted, active,
visible window. This observation cannot prove application-owned layout or
overlay stability: every owner-affecting mutation must explicitly revoke
it before changing state, and consumers lacking such evidence must remain
disabled. No input origin, permission, or consumer activation is added.
`GPUI-INTERACTION-SOURCE-MANIFEST.tsv` lists every original/patched file,
mode and content hash; no original archive file was removed. All original
crate manifests/locks, resources, notices and Apache-2.0 license files
are retained unmodified. The component's original Apache-2.0 text is
also copied under `native/licenses` for the packaging boundary; the
existing gpui-pre notice already matches its archive exactly.

The native root and standalone GPUI bridge roots patch those two crate
identities to repository-relative paths. No feature, package version,
other dependency source or native consumer is changed. The new API is a
read-only revocation witness, not ownership/input provenance or consent;
existing VNC/RDP/MultiExec paths are not enabled by it. Platform-native
modal completion without evidence intentionally retires the optional
witness, rather than rearm. Full source compilation, target/platform GUI
acceptance, review of provider resources/embedded asset obligations and
consumer-specific lifecycle proof remain necessary before any product
activation or distribution clearance.

Standalone RDP bridge previously did not commit its standalone lock.
Its portable lock is seeded from the exact previous native workspace
lock and pruned by offline Cargo resolution (906 identities; no package
identity/version added relative to that native seed). The source swap
then removes only the registry source/checksum records of these two
GPUI crate identities. The original archives remain independently pinned
by the hashes above.


## Optional core input provenance seam (follow-up)

This follow-up changes only the already pinned gpui-pre core. The historical
statement above that the interaction-witness patch provided no input-origin
claim remains accurate for that earlier patch. This new seam preserves
`KeyDownEvent` and `PlatformInput` layouts, constructors and all existing
`PlatformWindow::on_input` implementations. The optional object-safe
`on_input_with_origin` default forwards every event as Unknown. No platform
implementation has been changed or enabled.

Only the private installed Window platform callback can pass a backend
origin into the core dispatch path. Public event/keystroke dispatch is
Unknown. Positive backend assertions have a single synchronous original
borrowed keydown bubble scope and retain no authority in pending keymaps,
capture, action/observer, text/IME, native-view or replay routes. Nested
dispatch across windows/apps retires the older scope permanently; checked
generation, current painted interaction epochs and exact window/event
address equality are required, with one-time consumption and no pointer
dereference. The new public consumer provides no origin setter or reusable
permission. These are compatible API changes, not physical/hardware trust
proof, and no backend, native MultiExec, RDP or VNC is activated. Compromised
or dishonest backend/process behavior is outside this API's authority
contract. Real backend origin verification, independent injection/IME
acceptance, and caller-specific recipient/consent checks remain required.

Core source tests cover immediate capture/bubble dispatch, public/nested
reentry, epoch retirement and scope lifetime. TestWindow itself reports
inactive and therefore cannot establish a positive public hardware witness;
the positive internal test explicitly exercises private dispatcher
candidate plumbing only. This does not establish actual GUI/device delivery
or cross-platform hardware provenance. The 469-file source manifest updates
patched hashes/sizes only; original archive checksums, package versions,
features, locks, notices and platform crates are unchanged.
