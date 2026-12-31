# Native terminal encoding core and explicit advanced direct SSH transport

Fixed Tauri 98fb921 terminalEncodingOptions lists UTF-8, GBK, GB18030, Big5,
EUC-JP, ISO-2022-JP, Shift_JIS and EUC-KR. Its TerminalOutputDecoder uses
encoding_rs::new_decoder_without_bom_handling with streaming strict error
checking. Native reuses its already pinned encoding_rs 0.8.44 dependency,
no new dependencies or custom codec. Unknown labels are rejected, not
silently replaced. ISO-2022-JP is recognized but unavailable: actual
encoding_rs treats ESC '[' (ordinary ANSI SGR) as malformed in its
designation state, so a terminal-aware, verified parser boundary is
required before claiming support. No such boundary is invented here.

UTF-8 output passes raw chunks unchanged, preserving the existing
Alacritty behavior for malformed bytes, BOM, controls and fragmenting.
The other six encodings use one independent strict streaming decoder per
connection. ASCII (including 7-bit ANSI/OSC/C0/DEL) is preserved; multibyte
characters can span chunks. Raw 8-bit C1 byte semantics are not supported
as a separate control channel: those bytes may belong to legacy multibyte
characters. Invalid legacy bytes or incomplete sequence at EOF are fatal;
partial output from that call is discarded, the decoder is retired and
no replacement/retry/fallback is attempted. EOF finalizes once. Each
input chunk is at most 64 KiB; a transport must split larger packets before
calling, in order. Worst-case UTF-8 output allocation <= 4*64KiB+16 bytes.

User text is a distinct move-only non-Debug TerminalText, bounded 64 KiB
UTF-8 and permitting only printable text and CR/LF/TAB separators.
Raw keys, generated CSI/OSC/DSR, mouse, protocol framing, and paste
bracket control bytes are not text. Legacy encoding uses no replacement
or numeric-reference fallback. An exact decoded roundtrip is mandatory:
even nominally mappable Shift_JIS yen/overline may become a shell
backslash/tilde, so lossy aliases are rejected. Output text buffers are
bounded; held text/byte wrappers zeroize on drop, and ownership moved
out is the caller's responsibility. No payload-bearing diagnostics.
UTF-8 typed text moves directly as existing UTF-8 bytes.

The explicit Connection::start_direct_advanced path now integrates these
six legacy codecs into its real direct SSH transport. Every generation owns
one streaming decoder from pre-PTY acknowledgement, pre-shell acknowledgement,
and the ready interactive stream through EOF. UTF-8 continues the old raw
parser path without allocations/normalization. Data and ExtendedData use
one ordered stream; incoming packets are split into bounded chunks. The
existing receive-only logger emits original post-shell-ACK bytes before
decode, never reconstructed UTF-8 or outgoing input. Passive OSC7 still
observes raw URI bytes; no SFTP/exec content or filenames are transcoded.
Generated VT replies, ASCII controls and mouse/cursor sequences stay raw.
Incomplete or malformed legacy chunks end the connection with a payload-free
error; clean EOF finalizes once, rejects subsequent writes, never retries.
Cancellation is not treated as an asserted remote EOF.

Explicit Input::Text(TerminalText) is the non-Clone, redacted-Debug user
text path. Legacy Input::Bytes accepts only ASCII bytes; unmappable or
lossy-alias text refuses atomically and reports a local notice, without
sending or terminating the connection. Ordinary paste retains its original
normalization/bracket-mode checks, encodes only the payload, and adds
raw bracket wrappers only after successful encoding. Automatic SFTP path
token insertion on a legacy terminal is explicitly unavailable rather
than guessing filesystem encoding. The existing reviewed command/macro/
MultiExec admission remains UTF-8-only; no changes to stored profiles,
desktop keyboard/IME dispatch, selectors, saved/temporary/session restore,
batch, forward, proxy, jump, X11 or vault routes. This is the explicit
core API slice, not a completed user-facing encoding preference.

Synthetic tests exercise independent fixed GBK/GB18030/Big5/Shift_JIS/
EUC-JP/KR wire bytes, one-byte fragmentation through actual Alacritty,
real ANSI color/OSC/DSR, complete ASCII, invalid/truncated/oversized
legacy state, UTF-8 passthrough, independent decoders, ISO collision,
strict text/alias rejection and bounds. No real user or remote data.

The actual loopback fixture uses fixed GBK bytes across PTY/shell ACKs and
post-ACK Data/ExtendedData, actual Alacritty ANSI/OSC/DSR rendering, typed
wire and bracketed paste, refusal of unmappable/raw/path input, truncated
and malformed output followed by an independent new connection, and valid
EOF. Direct Connection API does not expose log admission; raw receive
logging order is preserved in the shared worker source and existing log
tests, but a legacy session log capture requires a future PaneSession
advanced-route integration. No real remote endpoint or user data.
