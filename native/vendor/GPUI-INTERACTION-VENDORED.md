# GPUI interaction invalidation seam (candidate; no native consumer)

The two directories next to this file are the original published crates
from the existing locked GPUI dependency graph, with one reviewed additive
source patch. Their exact archive SHA-256 values match the previous Cargo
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
