# NexaTerm experimental vnc-rs source vendor

This is a source-only, unpublished, repository-local dependency of
`experimental/vnc-strict-probe`. It is NOT a second VNC implementation and
does not enable an application feature. The host feature
`native-vnc-preview` remains explicitly opt-in and default off.

## Exact provenance and modifications

- Fork source: [nyakang/vnc-rs](https://github.com/nyakang/vnc-rs), upstream
  commit `76c47c318a57a334bdb3d2110833899b2aee9351`, inherited from the
  NyaTerm VNC integration lineage. The original crate is
  [HsuJv/vnc-rs](https://github.com/HsuJv/vnc-rs) 0.6.0.
- NexaTerm-reviewed stacked fork Git tree:
  `85f8aa2e42b4da5a244ae89f4aed0da1f64749ac`.
  A canonical Git binary diff from the pinned upstream commit to that
  complete reviewed tree (not a diff against a downloaded branch tip)
  is 39,276 bytes, SHA-256
  `2dc20ef7ef698473c8dc19fd4488a284f5c6d295793a91eda84bae3ecd24e6d9`.
  The source and blob hashes in `SOURCE-MANIFEST.tsv` identify the
  exact reviewed subset and all vendor files needed to reconstruct it.
- The modified upstream source files are
  `src/client/connection.rs` (strict authenticated Raw adapter, bounded
  events, strict worker joins, reviewed input, ordered update timing),
  `src/client/connection/output.rs` (sanitized errors),
  `src/client/connection/tests.rs` and the added
  `src/client/connection/strict_raw_tests.rs` (regressions),
  `src/client/messages.rs` (reviewed input wire admission),
  `src/codec/tight.rs` (audited parser/format correction), and
  `src/event.rs` (strict update boundary). The source is copied
  byte-for-byte from the exact reviewed fork; this relocation changes no
  Rust code. The sole vendor manifest adjustment is `publish = false`.
- Original root `README.md`, `LICENSE-MIT` and `LICENSE-APACHE` are
  byte-for-byte pinned upstream files. Preserve original author and
  copyright notices, including the MIT notices within
  `src/client/security/des.rs` (Boucher, Antoni, 2016) and
  `src/codec/zlib.rs` (whitequark, 2016). The upstream manifest declares
  `MIT OR Apache-2.0`; both alternatives and embedded notices are retained.
  Copies for eventual binary attribution are also in `native/licenses`.
  This is provenance/notice preservation, not a release-wide legal audit.
- Preserve all existing library/unit-test Rust sources and the upstream
  `tests/authentication.rs` synthetic in-memory peer regression. No
  persisted credentials, private-key/certificate files, fixture assets,
  fuzz corpus, sample clients/examples, extra documentation, git metadata,
  build outputs or external symlinks are included. The original README
  may link to omitted optional upstream examples/docs; use the exact
  upstream commit to inspect them. Standalone `Cargo.lock` is the exact
  prior root-tested local fork lock, not a file tracked at upstream commit.

Source manifest entries include each actual byte SHA-256 and reviewed Git
blob identifier. The original Cargo.toml digest differs from the vendor
digest only by the explicit publish prohibition. Do not regenerate vendor
source, change the upstream pin, normalize source line endings, apply a
different fork patch or use a remote/development checkout silently. Future
updates require an audited new manifest, lock/notice review and test gate.

## Validation scope

Use the repository-relative path in the adapter manifest; it requires no
neighbor checkout. The vendor is excluded from the main workspace, so it
does not become an independently default-built member. Its own locked
metadata/tests can be run via its manifest, alongside the existing adapter
and GPUI bridge standalone workspaces. Maintain the strict reviewed
X509Vnc/Raw-only host boundary; the mature library's legacy entry points
do not authorize alternate product security modes. No rate/lifetime,
credential, rendering, key/pointer, close or trust behavior is changed by
this source relocation.

The parent native Cargo.lock and both experimental Cargo.lock files must
remain byte-for-byte unchanged when moving the package path; neither the
lockfile's local package ID nor a mutable path alone is a source content
pin. All releases still require the separately reviewed actual enabled
platform dependency graph/asset/license audit, source build, tests,
security/lifecycle and physical GUI/device acceptance before activation.
