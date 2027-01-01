# Strict NLA first authenticated frame candidate

Independent experimental workspace; no production entry, no main lock edits.
This source-only test targets the exact IronRDP revision
a0d1161d035d53c4cd5a54f8b87569394e86f5c0. The upstream MIT OR Apache-2.0
connector/session/server examples define the reusable APIs; no copied
protocol codec. The fixture uses generated, ephemeral rcgen CA and leaf
keys in memory, synthetic username/password only, numeric loopback one
socket, strict verified DNS SAN, exact HYBRID/HYBRID_EX before credentials,
explicit client denial of all additional network requests, no optional
channels/gateway/redirect/reconnect. The high-level server internally
constructs a network client, so these tests are deliberately ignored by
default and must be run in an egress-disabled environment allowing only
loopback. Do not invoke them on an ordinary connected host without that
isolation. No real server or real user credential.

The positive oracle counts one CredSSP-delegated exact credential acceptance
and one server bitmap, then requires the actual mature client decoder to
produce the complete known two-color 320x200 RGBA frame (RGB verified).
The X.224 routing cookie is a fixed non-secret label (the upstream default would put username in the pre-TLS cookie). Negative modes include wrong SAN/CA/fixture password and TLS-only/legacy
server, no accepted auth or first frame. Test private key is never persisted.
The test caps negotiated dimensions, PDU count, already-framed PDU lengths,
and total duration; this is a controlled fixture, not proof hostile-peer
decoder pre-allocation is bounded. Production integration needs separate
resource bounds, verified hostile-peer tests, actual Windows interoperability
and GPUI paint/input/close tests.

No isolated lock has yet been generated and this candidate has not been
compiled. Review actual resolved transitive dependencies/licenses (server
links reqwest infrastructure even when not used; optional native features
must stay disabled), generate an independent lock and build in a disposable
working tree. Running the tests is a separate, deliberate no-egress gate.

Source references:
https://github.com/Devolutions/IronRDP/blob/a0d1161d035d53c4cd5a54f8b87569394e86f5c0/crates/ironrdp/examples/server.rs
https://github.com/Devolutions/IronRDP/blob/a0d1161d035d53c4cd5a54f8b87569394e86f5c0/crates/ironrdp/examples/screenshot.rs
https://github.com/Devolutions/IronRDP/blob/a0d1161d035d53c4cd5a54f8b87569394e86f5c0/crates/ironrdp-server/src/server.rs
https://github.com/Devolutions/IronRDP/blob/a0d1161d035d53c4cd5a54f8b87569394e86f5c0/crates/ironrdp-async/src/framed.rs
