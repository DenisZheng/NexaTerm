//! Bounded admission to the existing ssh-key PPK implementation.
//! The text envelope is validated before the decoder can allocate Argon2
//! memory or consume a single-use passphrase. No cryptography is reimplemented.
use super::{KeyPassphrase, StartError};
use russh::keys::{HashAlg, PrivateKey};
use ssh_key::Error;

const PREFIX: &str = "PuTTY-User-Key-File-";
const MAX_PPK_BYTES: usize = 64 * 1024;
// KiB; the library derives the key twice (decryption and MAC).
const MAX_ARGON_MEMORY: u32 = 65_536;
const MAX_ARGON_PASSES: u32 = 64;
const MAX_ARGON_PARALLELISM: u32 = 4;
const MAX_ARGON_WORK: u32 = 524_288;

fn invalid() -> StartError {
    StartError::from("不支持此 PPK 私钥的格式或加密参数。")
}

pub(super) fn looks_like_ppk(text: &str) -> bool {
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with(PREFIX)
}

fn field<'a>(lines: &mut std::str::Lines<'a>, prefix: &str) -> Result<&'a str, StartError> {
    lines
        .next()
        .and_then(|line| line.strip_prefix(prefix))
        .ok_or_else(invalid)
}

fn integer(value: &str) -> Result<u32, StartError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    value.parse::<u32>().map_err(|_| invalid())
}

// Check the shape and exact decoded-length bounds before the real Base64
// decoder. PPK emits 64-character lines; reject embedded or nonfinal padding.
fn block(lines: &mut std::str::Lines<'_>, prefix: &str, max: usize) -> Result<usize, StartError> {
    let count = integer(field(lines, prefix)?)? as usize;
    if count == 0 || count > max.div_ceil(48) {
        return Err(invalid());
    }
    let mut encoded = 0usize;
    let mut padding = 0usize;
    for i in 0..count {
        let line = lines.next().ok_or_else(invalid)?;
        if line.is_empty() || line.len() > 64 || !line.len().is_multiple_of(4) {
            return Err(invalid());
        }
        if i + 1 != count && line.len() != 64 {
            return Err(invalid());
        }
        let body = line.trim_end_matches('=');
        let pad = line.len() - body.len();
        if body.is_empty()
            || pad > 2
            || (pad > 0 && i + 1 != count)
            || !body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        {
            return Err(invalid());
        }
        padding = pad;
        encoded += line.len();
    }
    let decoded = encoded / 4 * 3 - padding;
    if decoded == 0 || decoded > max {
        return Err(invalid());
    }
    Ok(decoded)
}

fn hex(value: &str, min: usize, max: usize) -> bool {
    value.len().is_multiple_of(2)
        && (min * 2..=max * 2).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate(text: &str) -> Result<bool, StartError> {
    if text.len() > MAX_PPK_BYTES {
        return Err(invalid());
    }
    let mut lines = text.lines();
    let header = field(&mut lines, PREFIX)?;
    let (version, algorithm) = header.split_once(": ").ok_or_else(invalid)?;
    if !matches!(version, "2" | "3")
        || !matches!(
            algorithm,
            "ssh-ed25519"
                | "ssh-rsa"
                | "ecdsa-sha2-nistp256"
                | "ecdsa-sha2-nistp384"
                | "ecdsa-sha2-nistp521"
        )
    {
        return Err(invalid());
    }
    let encrypted = match field(&mut lines, "Encryption: ")? {
        "none" => false,
        "aes256-cbc" => true,
        _ => return Err(invalid()),
    };
    let comment = field(&mut lines, "Comment: ")?;
    if comment.len() > 4096 || comment.contains(char::is_control) {
        return Err(invalid());
    }
    block(&mut lines, "Public-Lines: ", 1200)?;
    if version == "3" && encrypted {
        if !matches!(
            field(&mut lines, "Key-Derivation: ")?,
            "Argon2id" | "Argon2i" | "Argon2d"
        ) {
            return Err(invalid());
        }
        let memory = integer(field(&mut lines, "Argon2-Memory: ")?)?;
        let passes = integer(field(&mut lines, "Argon2-Passes: ")?)?;
        let lanes = integer(field(&mut lines, "Argon2-Parallelism: ")?)?;
        if !(1..=MAX_ARGON_PARALLELISM).contains(&lanes)
            || !(8 * lanes..=MAX_ARGON_MEMORY).contains(&memory)
            || !(1..=MAX_ARGON_PASSES).contains(&passes)
            || memory
                .checked_mul(passes)
                .is_none_or(|work| work > MAX_ARGON_WORK)
            || !hex(field(&mut lines, "Argon2-Salt: ")?, 8, 64)
        {
            return Err(invalid());
        }
    }
    let private = block(&mut lines, "Private-Lines: ", 4096)?;
    if encrypted && !private.is_multiple_of(16) {
        return Err(invalid());
    }
    let mac = if version == "3" { 32 } else { 20 };
    if !hex(field(&mut lines, "Private-MAC: ")?, mac, mac) || lines.next().is_some() {
        return Err(invalid());
    }
    Ok(encrypted)
}

pub(super) fn load_ppk(
    text: &str,
    phrase: Option<KeyPassphrase>,
) -> Result<PrivateKey, StartError> {
    // Optional UTF-8 BOM only. Do not trim a MAC-bound comment or accept a
    // malformed prefix through another decoder.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let encrypted = validate(text)?;
    let phrase = match (encrypted, phrase) {
        (true, None) => return Err(StartError::PassphraseRequired),
        (false, Some(_)) => return Err(StartError::from("私钥已变更，请取消后重新打开连接。")),
        (false, None) => None,
        (true, Some(mut phrase)) => {
            // ssh-key's API takes String ownership. Transfer the original
            // allocation; the dependency does NOT guarantee zeroization of
            // every internal buffer, see NATIVE-PPK.md.
            Some(std::mem::take(&mut *phrase.0))
        }
    };
    let key = PrivateKey::from_ppk(text, phrase).map_err(|err| {
        // Upstream PpkParseError is not re-exported. Only classify the exact
        // known MAC error for encrypted files; never expose raw parser text.
        if encrypted
            && matches!(&err, Error::Ppk(_))
            && err.to_string() == "PPK parsing error: incorrect MAC"
        {
            StartError::PassphraseRejected
        } else {
            invalid()
        }
    })?;
    // Bound RSA component sizes before any expensive signing/validation,
    // including inconsistent encrypted private parameters.
    if let Some(rsa) = key.key_data().rsa() {
        let p = rsa.private();
        if !(2048..=8192).contains(&rsa.key_size())
            || rsa.public().e().as_bytes().len() > 8
            || [p.d(), p.p(), p.q(), p.iqmp()]
                .iter()
                .any(|x| x.as_bytes().len() > 1025)
        {
            return Err(invalid());
        }
    }
    // Verify public/private consistency locally before requesting SSH auth.
    let proof = key
        .sign(
            "nexaterm-local-ppk-validation",
            HashAlg::Sha256,
            b"key consistency",
        )
        .map_err(|_| invalid())?;
    key.public_key()
        .verify("nexaterm-local-ppk-validation", b"key consistency", &proof)
        .map_err(|_| invalid())?;
    Ok(key)
}

#[cfg(test)]
#[path = "../../tests/support/ppk_runtime.rs"]
mod ppk_runtime;

#[cfg(test)]
mod tests {
    use super::*;
    // Existing tracked Tauri fixtures; do not duplicate their key material.
    const CLEAR: &str = include_str!("../../../../src-tauri/src/terminal/fixtures/id_ed25519.ppk");
    const ENC: &str =
        include_str!("../../../../src-tauri/src/terminal/fixtures/id_ed25519_enc.ppk");
    const RSA: &str = include_str!("../../../../src-tauri/src/terminal/fixtures/id_rsa_3072.ppk2");

    #[test]
    fn valid_ppk_v2_v3_and_bom_crlf() {
        assert!(load_ppk(CLEAR, None).is_ok());
        assert!(load_ppk(RSA, None).is_ok());
        assert!(load_ppk(&format!("\u{feff}{}", CLEAR.replace('\n', "\r\n")), None).is_ok());
        assert!(matches!(
            load_ppk(CLEAR, KeyPassphrase::new("unused".into())),
            Err(StartError::Failed(_))
        ));
    }

    #[test]
    fn encrypted_ppk_is_single_use_and_mac_is_checked() {
        let (clear, encrypted) = ppk_runtime::ed25519_pair();
        assert!(matches!(
            load_ppk(&encrypted, None),
            Err(StartError::PassphraseRequired)
        ));
        assert!(matches!(
            load_ppk(&encrypted, KeyPassphrase::new("wrong".into())),
            Err(StartError::PassphraseRejected)
        ));
        let encrypted = load_ppk(&encrypted, KeyPassphrase::new("123".into()))
            .ok()
            .unwrap();
        let clear = load_ppk(&clear, None).ok().unwrap();
        assert_eq!(
            encrypted.public_key().to_bytes().unwrap(),
            clear.public_key().to_bytes().unwrap()
        );
    }

    #[test]
    fn putty_fixed_width_ed25519_high_and_low_nonzero_seeds() {
        use ppk_runtime::Ed25519SeedShape::{HighBit, LowNonzero};
        for shape in [HighBit, LowNonzero] {
            let (clear, encrypted, expected) = ppk_runtime::ed25519_pair_with_shape(shape);
            let clear = load_ppk(&clear, None).ok().expect("valid fixed-width seed");
            let encrypted = load_ppk(&encrypted, KeyPassphrase::new("123".into()))
                .ok()
                .expect("valid encrypted fixed-width seed");
            assert_eq!(clear.public_key().to_bytes().unwrap(), expected);
            assert_eq!(encrypted.public_key().to_bytes().unwrap(), expected);
        }
    }

    #[test]
    fn pinned_decoder_fails_closed_for_putty_fixed_width_leading_zero_seed() {
        // Known ssh-key rc.10 limitation: it reads a fixed 32-byte PuTTY
        // seed as a signed mpint and rejects an unnecessary sign pad. This
        // seed is actually a byte string, so its initial zero is meaningful.
        // Invert to a positive test when adopting the fixed upstream parser.
        let (clear, encrypted, _) =
            ppk_runtime::ed25519_pair_with_shape(ppk_runtime::Ed25519SeedShape::LeadingZero);
        assert!(matches!(load_ppk(&clear, None), Err(StartError::Failed(_))));
        assert!(matches!(
            load_ppk(&encrypted, None),
            Err(StartError::PassphraseRequired)
        ));
        assert!(matches!(
            load_ppk(&encrypted, KeyPassphrase::new("123".into())),
            Err(StartError::Failed(_))
        ));
    }

    #[test]
    fn supported_ecdsa_curves_verify_public_private_consistency() {
        for curve in [
            ssh_key::EcdsaCurve::NistP256,
            ssh_key::EcdsaCurve::NistP384,
            ssh_key::EcdsaCurve::NistP521,
        ] {
            let (sample, expected) = ppk_runtime::ecdsa(curve);
            let loaded = load_ppk(&sample, None)
                .ok()
                .expect("ephemeral ECDSA fixture");
            assert_eq!(loaded.public_key().to_bytes().unwrap(), expected);
        }
    }

    #[test]
    fn encrypted_v2_rsa_uses_legacy_bounded_decoder() {
        let (sample, expected) = ppk_runtime::encrypted_rsa_v2();
        assert!(matches!(
            load_ppk(&sample, None),
            Err(StartError::PassphraseRequired)
        ));
        assert!(matches!(
            load_ppk(&sample, KeyPassphrase::new("wrong".into())),
            Err(StartError::PassphraseRejected)
        ));
        let key = load_ppk(&sample, KeyPassphrase::new("123".into()))
            .ok()
            .unwrap();
        assert_eq!(key.public_key().to_bytes().unwrap(), expected);
    }

    #[test]
    #[ignore = "full upstream Argon2 fixture is slow in debug; run explicitly"]
    fn upstream_encrypted_ppk_sample_loads() {
        let encrypted = load_ppk(ENC, KeyPassphrase::new("123".into()))
            .ok()
            .unwrap();
        let clear = load_ppk(CLEAR, None).ok().unwrap();
        assert_eq!(
            encrypted.public_key().to_bytes().unwrap(),
            clear.public_key().to_bytes().unwrap()
        );
    }

    #[test]
    fn invalid_fields_and_costs_are_rejected_even_before_prompt() {
        for (old, new) in [
            ("File-3:", "File-9:"),
            ("ssh-ed25519", "ssh-dss"),
            ("aes256-cbc", "aes128-cbc"),
            ("Argon2id", "Argon3"),
            ("Argon2-Memory: 8192", "Argon2-Memory: 4294967295"),
            ("Argon2-Memory: 8192", "Argon2-Memory: 65536"),
            ("Argon2-Passes: 34", "Argon2-Passes: 0"),
            ("Argon2-Passes: 34", "Argon2-Passes: 65"),
            ("Argon2-Parallelism: 1", "Argon2-Parallelism: 5"),
            ("Argon2-Parallelism: 1", "Argon2-Parallelism: 0"),
            (
                "Argon2-Salt: 63d1d43f7bf7700720496646a2f5ec17",
                "Argon2-Salt: 1234",
            ),
            ("Public-Lines: 2", "Public-Lines: 2000000"),
            ("Private-Lines: 1", "Private-Lines: 2000000"),
            (
                "Argon2-Memory: 8192",
                "Argon2-Memory: 8192\nArgon2-Memory: 8192",
            ),
            ("Private-MAC: ", "Private-MAC: 00"),
        ] {
            let text = ENC.replace(old, new);
            assert_ne!(text, ENC);
            assert!(matches!(load_ppk(&text, None), Err(StartError::Failed(_))));
        }
        assert!(matches!(
            load_ppk(&format!("{ENC}Encryption: none\n"), None),
            Err(StartError::Failed(_))
        ));
        assert!(matches!(
            load_ppk(&format!("{ENC}{}", "x".repeat(MAX_PPK_BYTES)), None),
            Err(StartError::Failed(_))
        ));
        assert!(matches!(
            load_ppk(&format!(" {ENC}"), None),
            Err(StartError::Failed(_))
        ));
    }
}
