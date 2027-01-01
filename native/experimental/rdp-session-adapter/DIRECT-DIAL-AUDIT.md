# Reviewed direct RDP connection candidate (experimental, not release-ready)

The default socket-supplied fixture route still rejects anything but exact
numeric loopback. `reviewed-direct-dial` is an opt-in compile feature with a
separate `DirectEndpointReview` / `ReviewedDirectEndpoint` / `reserve_direct`
/ `DirectSessionAttempt::run` chain. No app feature currently enables it. The
feature admits an exact numeric endpoint for future Windows integration, but
this work runs only synthetic loopback/mocked dial tests. Do not enable it in a
shipping application yet.

Review must display endpoint, distinct TLS identity, exact supplied root DER
hashes, leaf SHA-256, NLA-only mode, access, size, lease and route before a human
confirmation. No host resolution, proxy, alternative address, protocol fallback,
retry, stored-password retrieval or silent root replacement. One move-only
attempt uses the owner's generation/nonce and the reservation-time absolute
connect deadline (including socket dial, TLS, NLA and first complete frame).
The same TCP stream is rechecked by peer address before any bytes and after TLS
verification; credential supplier runs only after CA, hostname/IP SAN, leaf pin
and exact NLA protocol agree, and checks cancellation/deadline before and after
the one callback. A kernel connection already started may briefly complete while
cancellation races; the future and its sole resulting socket are dropped and
are never reused. A positive terminal receipt requires the scoped attempt to
return; dropping a task without receipt intentionally does not release owner.
The caller must not spawn a detached credential supplier. No automatic DNS or
reconnect occurs on loss of transport. User-preview frames/input remain bounded
by the previous adapter.

## Verified source observations on credential memory and logging

Pinned IronRDP a0d1161 guarded connector, SSPI **0.24.0**, secrecy **0.10.3**:

- `crates/ironrdp-connector/src/lib.rs` `Credentials::UsernamePassword` uses a
  plain `String` password (`Debug` redacted, no `Drop` implementation).
  `credssp/mod.rs::CredsspSequence::init_for_connector` clones it into
  `init_with_mode`; that function builds `sspi::AuthIdentity` through
  `password.to_owned().into()` (another copy). The companion optional fork
  guard scrubs the intermediate owned connector clone on unwind/early return
  and success; the adapter's `ScopedConnector` scrubs its original password
  after NLA or on drop, and its source `RdpCredential` zeroizes on drop.
- `sspi/src/auth_identity.rs` has `AuthIdentity.password: SecretString` and
  `AuthIdentityBuffers.password: SecretBox<ZeroizedUtf16String>`; `secrecy`
  `SecretBox::Drop` invokes `Zeroize`; the UTF16 wrapper implements Zeroize.
  `sspi/src/credssp/mod.rs::CredSspClient` owns `credentials`, context and
  `credentials_handle`; `acquire_credentials_handle` fills the latter;
  `sspi/src/ntlm/mod.rs::Ntlm` owns identity and secret signing/session keys.
  Adapter consumes the finished sequence in `complete_credssp`; errors or
  cancellation drop the owned future/sequence. There is no reauthentication
  cache in the adapter. This is ownership/lifetime evidence, not proof of
  scrubbing every transitive object or old allocation.
- **Remaining production blocker:** `sspi/src/credssp/ts_request/mod.rs`
  `write_ts_credentials` builds ASN.1 `OctetStringAsn1` from a plaintext
  `encoded_credentials.expose_secret().to_vec()` and returns a plain
  `Vec<u8>`. `credssp/mod.rs::encrypt_ts_credentials` passes that temporary to
  `encrypt_message`, which copies to mutable `data` before encryption; error
  paths and ASN.1 fields are not demonstrated zeroizing. Native paging/dumps,
  old Vec allocations, possible SSPI crypto temporaries remain unaudited.
  `WriteBuf::clear` shrinks without scrubbing; adapter only scrubs the current
  owned allocation on drop. Do not claim complete allocator zeroization.
- **Concrete log issue:** SSPI `write_ts_credentials` is annotated
  `#[instrument(level = "trace", ret)]`, where return is plaintext credentials.
  IronRDP tracing enables log bridging. Feature enables `tracing` and `log`
  both debug/release static INFO maximum, and direct admission checks BOTH
  resolved constants (another dependency could alter release max features).
  This blocks the identified DEBUG/TRACE paths, not proof that no other log
  can contain sensitive info. This setting affects the entire resolved Rust
  workspace; maintain this policy and inspect effective feature tree. No
  logging of protocol payloads or raw errors in UI/telemetry. Release must
  review remaining INFO/WARN/ERROR logs and secret-copy paths separately.

## Build, packaging and notices before integration

- Exact guarded fork pin + source patch trees are required; this standalone
  `Cargo.toml` uses relative local fork paths for tests. Product source must
  vendor or pin an independently reviewable immutable fork revision, not a
  local path or the unpatched crates.io connector. Preserve lock/checksums.
  No dependency provider substitution; ensure strict bitmap exact-damage patch,
  framing, MCS/GCC/activation, credential guard and input gates are present.
- IronRDP root workspace license is `MIT OR Apache-2.0` with both
  `LICENSE-MIT`, `LICENSE-APACHE`; SSPI 0.24.0 manifest has the same dual
  license and both files. Record chosen license and include required copyright,
  notice, source-modification and license texts for all shipped runtime crates;
  third-party transitive closure must be separately generated for exact
  `x86_64-pc-windows-msvc` release target (`cargo metadata --locked` / `cargo
  tree -e normal`, features and registry checksum/license files). Do not use
  dev-dependency fixture server/test CA stack as production payload.
- Current `cargo tree --locked --offline --features reviewed-direct-dial
  --target x86_64-pc-windows-msvc -e normal --depth 1` succeeds (dependency
  graph only, not Windows compile). Direct graph includes pinned rustls/ring,
  connector/core/tokio/PDU/session/graphics, Tokio, sha2, zeroize, tracing/log,
  x509-cert. Connector transitively enables SSPI `scard`, Windows SDK bindings,
  winscard and cryptoki per lock even though runtime policy is NTLM only; audit
  target features/imports and native linker/redistributable requirements, do
  not assert pure-Rust/no DLLs without actual MSVC build/dependency inspection.
- Real Windows embedded GPUI paint/input focus/orphan cleanup, credential
  workers, architecture, release build, artifact notarization/signing policy,
  real RDP server interop and hostile TLS/CredSSP parsing/security tests remain
  required. Existing external RDP mode must remain separate until these gates
  complete; native feature alignment is not proven by synthetic tests.
