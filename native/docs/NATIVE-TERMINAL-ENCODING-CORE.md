# Native terminal encoding core (no transport integration yet)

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

Actual future worker integration must distinguish text input/paste/IME/
reviewed command from raw terminal control and generated replies; preserve
raw output logging before decoded parser ingestion, apply strict fatal
errors without silently dropping/skipping/retrying bytes, reset on new
connection, flush decoder at EOF, keep exec/SFTP and protocol bytes
unchanged. This slice intentionally does not change any worker, profile,
GUI, connection behavior, raw log, or remote data.

Synthetic tests exercise independent fixed GBK/GB18030/Big5/Shift_JIS/
EUC-JP/KR wire bytes, one-byte fragmentation through actual Alacritty,
real ANSI color/OSC/DSR, complete ASCII, invalid/truncated/oversized
legacy state, UTF-8 passthrough, independent decoders, ISO collision,
strict text/alias rejection and bounds. No real user or remote data.
