//! Pure per-terminal stream codec. Keep raw protocol/control paths separate
//! from typed user text. No transport, persistence, or logging is performed.
use encoding_rs::{
    BIG5, Decoder, DecoderResult, EUC_JP, EUC_KR, EncoderResult, Encoding, GB18030, GBK, SHIFT_JIS,
    UTF_8,
};
use zeroize::Zeroizing;

pub const MAX_WIRE_CHUNK: usize = 64 * 1024;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_DECODED_BYTES: usize = 4 * MAX_WIRE_CHUNK + 16;
pub const MAX_ENCODED_BYTES: usize = 4 * MAX_TEXT_BYTES + 16;
const MAX_ROUNDTRIP_BYTES: usize = 4 * MAX_ENCODED_BYTES + 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalEncoding {
    Utf8,
    Gbk,
    Gb18030,
    Big5,
    EucJp,
    Iso2022Jp,
    ShiftJis,
    EucKr,
}
impl TerminalEncoding {
    /// Fixed Tauri label inventory. A recognized but unavailable encoding
    /// remains explicit; never replace the user's choice with UTF-8.
    pub const ALL: [Self; 8] = [
        Self::Utf8,
        Self::Gbk,
        Self::Gb18030,
        Self::Big5,
        Self::EucJp,
        Self::Iso2022Jp,
        Self::ShiftJis,
        Self::EucKr,
    ];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Gbk => "gbk",
            Self::Gb18030 => "gb18030",
            Self::Big5 => "big5",
            Self::EucJp => "euc-jp",
            Self::Iso2022Jp => "iso-2022-jp",
            Self::ShiftJis => "shift-jis",
            Self::EucKr => "euc-kr",
        }
    }
    pub fn parse(label: &str) -> Result<Self, CodecError> {
        if label.len() > 32 || !label.is_ascii() {
            return Err(CodecError::InvalidLabel);
        }
        let normalized = label.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL
            .into_iter()
            .find(|e| e.label() == normalized)
            .ok_or(CodecError::InvalidLabel)
    }
    pub const fn supported(self) -> bool {
        !matches!(self, Self::Iso2022Jp)
    }
    fn codec(self) -> Result<&'static Encoding, CodecError> {
        Ok(match self {
            Self::Utf8 => UTF_8,
            Self::Gbk => GBK,
            Self::Gb18030 => GB18030,
            Self::Big5 => BIG5,
            Self::EucJp => EUC_JP,
            Self::ShiftJis => SHIFT_JIS,
            Self::EucKr => EUC_KR,
            // ISO-2022-JP designates character sets using ESC, which the
            // existing ANSI terminal stream also uses. Without a proven
            // parser boundary it cannot preserve ordinary terminal controls.
            Self::Iso2022Jp => return Err(CodecError::UnsupportedStateful),
        })
    }
    /// Strict, atomic text encoding; the input is not transport bytes.
    /// No replacement characters, numerical references or lossy aliases.
    pub fn encode_text(self, text: TerminalText) -> Result<EncodedText, CodecError> {
        let codec = self.codec()?;
        if self == Self::Utf8 {
            let mut text = text.0;
            return Ok(EncodedText(Zeroizing::new(
                std::mem::take(&mut *text).into_bytes(),
            )));
        }
        let mut encoder = codec.new_encoder();
        let cap = encoder
            .max_buffer_length_from_utf8_without_replacement(text.0.len())
            .filter(|&n| n <= MAX_ENCODED_BYTES)
            .ok_or(CodecError::OutputLimit)?;
        let mut out = Zeroizing::new(Vec::with_capacity(cap));
        let (result, read) =
            encoder.encode_from_utf8_to_vec_without_replacement(text.0.as_str(), &mut out, true);
        match result {
            EncoderResult::Unmappable(_) => return Err(CodecError::UnrepresentableText),
            EncoderResult::InputEmpty if read == text.0.len() => {}
            _ => return Err(CodecError::OutputLimit),
        }
        // Even nominally mapped legacy aliases can change the user's shell
        // text (e.g. Shift_JIS yen -> ASCII backslash). Require exact roundtrip.
        let mut verifier = codec.new_decoder_without_bom_handling();
        let cap = verifier
            .max_utf8_buffer_length_without_replacement(out.len())
            .filter(|&n| n <= MAX_ROUNDTRIP_BYTES)
            .ok_or(CodecError::OutputLimit)?;
        let mut roundtrip = Zeroizing::new(String::with_capacity(cap));
        let (result, read) =
            verifier.decode_to_string_without_replacement(out.as_slice(), &mut roundtrip, true);
        if !matches!(result, DecoderResult::InputEmpty)
            || read != out.len()
            || roundtrip.as_str() != text.0.as_str()
        {
            return Err(CodecError::LossyText);
        }
        if out
            .iter()
            .any(|&b| (b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t')) || b == 0x7f)
        {
            return Err(CodecError::ControlCharacter);
        }
        Ok(EncodedText(out))
    }
}

/// Errors are intentionally payload-free; never include malformed bytes or
/// unmappable text in diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    InvalidLabel,
    UnsupportedStateful,
    InputTooLarge,
    OutputLimit,
    MalformedOutput,
    UnrepresentableText,
    LossyText,
    ControlCharacter,
    Finished,
    Failed,
}

/// Only explicit printable user text and text separators. Raw ESC, key
/// controls, terminal-generated replies, mouse/CSI/OSC and transport bytes
/// do not belong here. Move-only, non-Debug, releases held text with zeroize.
#[derive(PartialEq, Eq)]
pub struct TerminalText(Zeroizing<String>);
impl TerminalText {
    pub fn new(text: String) -> Result<Self, CodecError> {
        let text = Zeroizing::new(text);
        if text.len() > MAX_TEXT_BYTES {
            return Err(CodecError::InputTooLarge);
        }
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(CodecError::ControlCharacter);
        }
        Ok(Self(text))
    }
}

/// Strictly encoded text; send it only via the explicitly reviewed input
/// path. Moving bytes out transfers ownership to that caller.
pub struct EncodedText(Zeroizing<Vec<u8>>);
impl EncodedText {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn into_bytes(mut self) -> Vec<u8> {
        std::mem::take(&mut *self.0)
    }
}

/// Decoded chunk for the UTF-8 terminal parser, never for the wire.
pub struct DecodedChunk(Zeroizing<Vec<u8>>);
impl DecodedChunk {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn into_bytes(mut self) -> Vec<u8> {
        std::mem::take(&mut *self.0)
    }
}

enum DecodeState {
    Utf8Passthrough,
    Legacy(Decoder),
    Finished,
    Failed,
}
/// One decoder owns exactly one connection's output stream. No Clone/Debug.
pub struct OutputDecoder {
    encoding: TerminalEncoding,
    state: DecodeState,
}
impl OutputDecoder {
    pub fn new(encoding: TerminalEncoding) -> Result<Self, CodecError> {
        let codec = encoding.codec()?;
        let state = if encoding == TerminalEncoding::Utf8 {
            DecodeState::Utf8Passthrough
        } else {
            DecodeState::Legacy(codec.new_decoder_without_bom_handling())
        };
        Ok(Self { encoding, state })
    }
    pub fn encoding(&self) -> TerminalEncoding {
        self.encoding
    }
    /// The transport must split larger packets into bounded chronological
    /// chunks before calling. Legacy malformed input discards this chunk's
    /// partial decoded output and permanently retires the decoder.
    pub fn decode(&mut self, data: &[u8]) -> Result<DecodedChunk, CodecError> {
        self.decode_inner(data, false)
    }
    /// EOF exactly once. Legacy buffered incomplete multibyte data fails;
    /// native UTF-8 is left to Alacritty exactly as before.
    pub fn finish(&mut self) -> Result<DecodedChunk, CodecError> {
        self.decode_inner(&[], true)
    }
    fn decode_inner(&mut self, data: &[u8], last: bool) -> Result<DecodedChunk, CodecError> {
        match self.state {
            DecodeState::Finished => return Err(CodecError::Finished),
            DecodeState::Failed => return Err(CodecError::Failed),
            _ => {}
        }
        if data.len() > MAX_WIRE_CHUNK {
            self.state = DecodeState::Failed;
            return Err(CodecError::InputTooLarge);
        }
        let result = match &mut self.state {
            // Native terminal already handles fragmented/invalid UTF-8.
            // Do not sanitize, join, drop BOM, or reinterpret any bytes.
            DecodeState::Utf8Passthrough => Ok(DecodedChunk(Zeroizing::new(data.to_vec()))),
            DecodeState::Legacy(decoder) => decode_legacy(decoder, data, last),
            DecodeState::Finished => Err(CodecError::Finished),
            DecodeState::Failed => Err(CodecError::Failed),
        };
        match &result {
            Err(_) => self.state = DecodeState::Failed,
            Ok(_) if last => self.state = DecodeState::Finished,
            Ok(_) => {}
        }
        result
    }
}
fn decode_legacy(
    decoder: &mut Decoder,
    data: &[u8],
    last: bool,
) -> Result<DecodedChunk, CodecError> {
    let cap = decoder
        .max_utf8_buffer_length_without_replacement(data.len())
        .filter(|&n| n <= MAX_DECODED_BYTES)
        .ok_or(CodecError::OutputLimit)?;
    let mut text = Zeroizing::new(String::with_capacity(cap));
    let (result, read) = decoder.decode_to_string_without_replacement(data, &mut text, last);
    match result {
        DecoderResult::Malformed(..) => Err(CodecError::MalformedOutput),
        DecoderResult::InputEmpty if read == data.len() => Ok(DecodedChunk(Zeroizing::new(
            std::mem::take(&mut *text).into_bytes(),
        ))),
        _ => Err(CodecError::OutputLimit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::{Terminal, Viewport};

    // Independent, fixed representative wire bytes, including a four-byte
    // GB18030 supplementary scalar. Do not derive expected bytes from codec.
    const FIXTURES: [(TerminalEncoding, &str, &[u8]); 6] = [
        (TerminalEncoding::Gbk, "中文", &[0xd6, 0xd0, 0xce, 0xc4]),
        (TerminalEncoding::Gb18030, "😀", &[0x94, 0x39, 0xfc, 0x36]),
        (TerminalEncoding::Big5, "中文", &[0xa4, 0xa4, 0xa4, 0xe5]),
        (TerminalEncoding::EucJp, "日本", &[0xc6, 0xfc, 0xcb, 0xdc]),
        (
            TerminalEncoding::ShiftJis,
            "日本",
            &[0x93, 0xfa, 0x96, 0x7b],
        ),
        (TerminalEncoding::EucKr, "한글", &[0xc7, 0xd1, 0xb1, 0xdb]),
    ];

    #[test]
    fn six_legacy_encodings_roundtrip_fixed_bytes_fragmented_with_real_ansi_parser() {
        for (encoding, expected, raw) in FIXTURES {
            let encoded = encoding
                .encode_text(TerminalText::new(expected.into()).unwrap())
                .unwrap();
            assert_eq!(encoded.as_bytes(), raw);
            let mut wire = b"\x1b]2;fixture\x07\x1b[31m".to_vec();
            wire.extend_from_slice(raw);
            wire.extend_from_slice(b"\x1b[0m\r\nnext\x1b[6n");
            let mut expected_utf8 = b"\x1b]2;fixture\x07\x1b[31m".to_vec();
            expected_utf8.extend_from_slice(expected.as_bytes());
            expected_utf8.extend_from_slice(b"\x1b[0m\r\nnext\x1b[6n");

            // Actual encoding_rs decoder state and actual Alacritty parser.
            let mut terminal = Terminal::new(Viewport::new(20, 3));
            let mut decoder = OutputDecoder::new(encoding).unwrap();
            let mut decoded = Vec::new();
            let mut replies = Vec::new();
            for byte in wire.chunks(1) {
                let chunk = decoder.decode(byte).unwrap();
                decoded.extend_from_slice(chunk.as_bytes());
                replies.extend(terminal.feed(chunk.as_bytes()));
            }
            let tail = decoder.finish().unwrap();
            decoded.extend_from_slice(tail.as_bytes());
            replies.extend(terminal.feed(tail.as_bytes()));
            assert_eq!(decoded, expected_utf8, "{}", encoding.label());
            assert_eq!(replies, ["\x1b[2;5R"]);
            let frame = terminal.frame();
            let first = frame.rows[0]
                .iter()
                .find(|run| run.text.contains(expected))
                .unwrap();
            assert!(first.foreground.is_some());
            assert!(frame.rows[1].iter().any(|run| run.text.contains("next")));
            assert!(matches!(decoder.decode(b"x"), Err(CodecError::Finished)));
        }
    }

    #[test]
    fn seven_bit_ascii_terminal_controls_are_all_preserved_in_supported_legacy_streams() {
        let ascii = (0u8..=127).collect::<Vec<_>>();
        for (encoding, _, _) in FIXTURES {
            let mut decoder = OutputDecoder::new(encoding).unwrap();
            let actual = decoder.decode(&ascii).unwrap();
            assert_eq!(actual.as_bytes(), ascii.as_slice(), "{}", encoding.label());
            assert!(decoder.finish().unwrap().as_bytes().is_empty());
        }
    }

    #[test]
    fn strict_malformed_and_truncated_legacy_state_is_terminal_not_replacement() {
        for (encoding, _, raw) in FIXTURES {
            // Every fixture starts with a multibyte lead. An ESC is not a
            // valid following byte for any of these legacy code units.
            let mut decoder = OutputDecoder::new(encoding).unwrap();
            assert!(decoder.decode(&raw[..1]).unwrap().as_bytes().is_empty());
            assert!(matches!(
                decoder.decode(b"\x1b[31m"),
                Err(CodecError::MalformedOutput)
            ));
            assert!(matches!(decoder.decode(b"later"), Err(CodecError::Failed)));
            assert!(matches!(decoder.finish(), Err(CodecError::Failed)));
            let mut eof = OutputDecoder::new(encoding).unwrap();
            assert!(eof.decode(&raw[..1]).unwrap().as_bytes().is_empty());
            assert!(matches!(eof.finish(), Err(CodecError::MalformedOutput)));
            assert!(matches!(eof.finish(), Err(CodecError::Failed)));
            // Valid ASCII prefix from the same malformed call is discarded.
            let mut full = OutputDecoder::new(encoding).unwrap();
            assert!(matches!(
                full.decode(&[b'A', raw[0], 0x1b]),
                Err(CodecError::MalformedOutput)
            ));
        }
    }

    #[test]
    fn utf8_passthrough_leaves_bom_invalid_and_fragmented_bytes_to_existing_parser() {
        let raw = [
            0xef, 0xbb, 0xbf, b'A', 0xf0, 0x9f, 0x98, 0x80, 0xff, 0x1b, b'[', b'm', 0xe4,
        ];
        let mut decoder = OutputDecoder::new(TerminalEncoding::Utf8).unwrap();
        let mut out = Vec::new();
        for chunk in raw.chunks(1) {
            out.extend(decoder.decode(chunk).unwrap().into_bytes());
        }
        assert_eq!(out, raw);
        assert!(decoder.finish().unwrap().as_bytes().is_empty());
        assert!(matches!(decoder.finish(), Err(CodecError::Finished)));
        let text = TerminalText::new("中😀\t\n".into()).unwrap();
        assert_eq!(
            TerminalEncoding::Utf8
                .encode_text(text)
                .unwrap()
                .into_bytes(),
            "中😀\t\n".as_bytes()
        );
    }

    #[test]
    fn independent_sessions_do_not_share_pending_multibyte_state() {
        let mut a = OutputDecoder::new(TerminalEncoding::Gbk).unwrap();
        let mut b = OutputDecoder::new(TerminalEncoding::Gbk).unwrap();
        assert!(a.decode(&[0xd6]).unwrap().as_bytes().is_empty());
        assert_eq!(b.decode(b"ASCII").unwrap().as_bytes(), b"ASCII");
        assert_eq!(a.decode(&[0xd0]).unwrap().as_bytes(), "中".as_bytes());
        assert!(a.finish().unwrap().as_bytes().is_empty());
        assert!(b.finish().unwrap().as_bytes().is_empty());
    }

    #[test]
    fn iso_2022_jp_is_explicitly_unavailable_and_actual_decoder_collides_with_ansi_escape() {
        let encoding = TerminalEncoding::parse("ISO_2022_JP").unwrap();
        assert_eq!(encoding.label(), "iso-2022-jp");
        assert!(!encoding.supported());
        assert!(matches!(
            OutputDecoder::new(encoding),
            Err(CodecError::UnsupportedStateful)
        ));
        assert!(matches!(
            encoding.encode_text(TerminalText::new("日本".into()).unwrap()),
            Err(CodecError::UnsupportedStateful)
        ));
        // Actual mature decoder treats ESC '[' (ANSI SGR) as malformed,
        // unlike ASCII-compatible stateless legacy encodings.
        let mut decoder = encoding_rs::ISO_2022_JP.new_decoder_without_bom_handling();
        let mut text = String::with_capacity(64);
        let (result, _) =
            decoder.decode_to_string_without_replacement(b"\x1b[31m", &mut text, true);
        assert!(matches!(result, DecoderResult::Malformed(..)));
    }

    #[test]
    fn user_text_is_bounded_strict_non_escaping_and_lossy_aliases_rejected() {
        assert!(matches!(
            TerminalText::new("safe\x1b[201~unsafe".into()),
            Err(CodecError::ControlCharacter)
        ));
        assert!(matches!(
            TerminalText::new("a\u{009b}b".into()),
            Err(CodecError::ControlCharacter)
        ));
        assert!(matches!(
            TerminalText::new("a".repeat(MAX_TEXT_BYTES + 1)),
            Err(CodecError::InputTooLarge)
        ));
        for encoding in [
            TerminalEncoding::Gbk,
            TerminalEncoding::Big5,
            TerminalEncoding::EucJp,
            TerminalEncoding::ShiftJis,
            TerminalEncoding::EucKr,
        ] {
            assert!(matches!(
                encoding.encode_text(TerminalText::new("😀".into()).unwrap()),
                Err(CodecError::UnrepresentableText)
            ));
        }
        assert!(matches!(
            TerminalEncoding::ShiftJis.encode_text(TerminalText::new("¥".into()).unwrap()),
            Err(CodecError::LossyText)
        ));
        assert!(matches!(
            TerminalEncoding::ShiftJis.encode_text(TerminalText::new("‾".into()).unwrap()),
            Err(CodecError::LossyText)
        ));
        for (encoding, _, _) in FIXTURES {
            let text = "ascii\tline\r\n";
            let encoded = encoding
                .encode_text(TerminalText::new(text.into()).unwrap())
                .unwrap();
            assert_eq!(encoded.as_bytes(), text.as_bytes());
            let max = "a".repeat(MAX_TEXT_BYTES);
            assert_eq!(
                encoding
                    .encode_text(TerminalText::new(max).unwrap())
                    .unwrap()
                    .as_bytes()
                    .len(),
                MAX_TEXT_BYTES
            );
            let mut decoder = OutputDecoder::new(encoding).unwrap();
            assert_eq!(
                decoder
                    .decode(&vec![b'x'; MAX_WIRE_CHUNK])
                    .unwrap()
                    .as_bytes()
                    .len(),
                MAX_WIRE_CHUNK
            );
            assert!(matches!(
                decoder.decode(&vec![0; MAX_WIRE_CHUNK + 1]),
                Err(CodecError::InputTooLarge)
            ));
            assert!(matches!(decoder.decode(b"later"), Err(CodecError::Failed)));
        }
        assert_eq!(
            TerminalEncoding::parse(" UTF_8 "),
            Ok(TerminalEncoding::Utf8)
        );
        assert_eq!(
            TerminalEncoding::parse("SHIFT_JIS"),
            Ok(TerminalEncoding::ShiftJis)
        );
        assert_eq!(
            TerminalEncoding::parse("utf-16"),
            Err(CodecError::InvalidLabel)
        );
        assert_eq!(TerminalEncoding::parse(""), Err(CodecError::InvalidLabel));
    }
}
