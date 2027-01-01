//! Test-only ephemeral PPK generation using locked ssh-key and crypto crates.
//! No embedded private key / encoded fixture or MAC. New random identities
//! exist only for the synthetic unit and loopback test lifetimes.
#![allow(dead_code)] // shared by unit and integration tests

use argon2::{Algorithm as ArgonAlgorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac, digest::KeyInit};
use sha1::{Digest, Sha1};
use sha2_fixture::Sha256;
use ssh_key::{
    Algorithm, Cipher, EcdsaCurve, Mpint, PrivateKey, encoding::Encode, private::RsaKeypair,
};
use std::fmt::Write as _;
use zeroize::Zeroizing;

const TEST_COMMENT: &str = "ephemeral loopback test only";
const V2_MAC_PREFIX: &str = "putty-private-key-file-mac-key";
const TEST_PASSWORD: &str = "123";

fn ssh_field(buffer: &mut Vec<u8>, bytes: &[u8]) {
    buffer.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
    buffer.extend_from_slice(bytes);
}
fn hex(bytes: &[u8]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(bytes.len() * 2));
    for b in bytes {
        write!(&mut *out, "{b:02x}").unwrap();
    }
    out
}
fn write_block(out: &mut String, name: &str, bytes: &[u8]) {
    let encoded = Zeroizing::new(STANDARD.encode(bytes));
    writeln!(out, "{name}-Lines: {}", encoded.len().div_ceil(64)).unwrap();
    for chunk in encoded.as_bytes().chunks(64) {
        writeln!(out, "{}", std::str::from_utf8(chunk).unwrap()).unwrap();
    }
}

/// Fresh keys only; caller owns both temporary in-memory representations.
/// The production decoder, not this serializer, is exercised by the tests.
fn ppk(key: &PrivateKey, version: u8, encrypted: bool) -> Zeroizing<String> {
    let public = key.public_key().to_bytes().unwrap();
    let mut private = Zeroizing::new(Vec::new());
    let algorithm = key.algorithm();
    match algorithm {
        Algorithm::Ed25519 => {
            let seed = key.key_data().ed25519().unwrap().private.as_ref();
            // PuTTY's actual eddsa_private_blob stores a length plus a
            // fixed-width unsigned little-endian seed, not a signed mpint.
            // Do not strip zero bytes or add a positive-sign byte.
            ssh_field(&mut private, seed);
        }
        Algorithm::Ecdsa { .. } => {
            let scalar = key.key_data().ecdsa().unwrap().private_key_bytes();
            Mpint::from_bytes(scalar)
                .unwrap()
                .encode(&mut *private)
                .unwrap();
        }
        Algorithm::Rsa { .. } => {
            let rsa = key.key_data().rsa().unwrap().private();
            for component in [rsa.d(), rsa.p(), rsa.q(), rsa.iqmp()] {
                component.encode(&mut *private).unwrap();
            }
        }
        _ => panic!("unsupported synthetic fixture algorithm"),
    }
    let algorithm = if matches!(algorithm, Algorithm::Rsa { .. }) {
        "ssh-rsa"
    } else {
        algorithm.as_str()
    };
    let encryption = if encrypted { "aes256-cbc" } else { "none" };
    let mut derived = Zeroizing::new([0u8; 80]);
    let mut v2_mac = Zeroizing::new(Vec::new());
    let salt = rand::random::<[u8; 16]>();
    if encrypted {
        // The MAC includes the padding bytes before encryption. Bounded
        // cost is for tests only, never offered as a production key policy.
        let padded = private.len().div_ceil(16) * 16;
        private.resize(padded, 0);
        if version == 3 {
            Argon2::new(
                ArgonAlgorithm::Argon2id,
                Version::V0x13,
                Params::new(64, 2, 1, None).unwrap(),
            )
            .hash_password_into(TEST_PASSWORD.as_bytes(), &salt, &mut *derived)
            .unwrap();
        } else {
            for counter in [0u32, 1] {
                let mut hash = Sha1::new();
                hash.update(counter.to_be_bytes());
                hash.update(TEST_PASSWORD.as_bytes());
                let start = counter as usize * 20;
                derived[start..start + 20].copy_from_slice(&hash.finalize());
            }
            // V2 uses the first 32 derived bytes and an all-zero IV.
            derived[32..48].fill(0);
        }
    }
    if version == 2 {
        let mut hash = Sha1::new();
        hash.update(V2_MAC_PREFIX.as_bytes());
        if encrypted {
            hash.update(TEST_PASSWORD.as_bytes());
        }
        v2_mac.extend_from_slice(&hash.finalize());
    }
    let mut mac_input = Zeroizing::new(Vec::new());
    for field in [
        algorithm.as_bytes(),
        encryption.as_bytes(),
        TEST_COMMENT.as_bytes(),
        public.as_slice(),
        private.as_slice(),
    ] {
        ssh_field(&mut mac_input, field);
    }
    let mac = if version == 2 {
        let mut hmac = Hmac::<Sha1>::new_from_slice(&v2_mac).unwrap();
        hmac.update(&mac_input);
        hex(&hmac.finalize().into_bytes())
    } else {
        let key = if encrypted { &derived[48..80] } else { &[] };
        let mut hmac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        hmac.update(&mac_input);
        hex(&hmac.finalize().into_bytes())
    };
    if encrypted {
        assert!(
            Cipher::Aes256Cbc
                .encrypt(&derived[..32], &derived[32..48], &mut private)
                .unwrap()
                .is_none()
        );
    }
    let mut out = Zeroizing::new(String::new());
    writeln!(&mut *out, "PuTTY-User-Key-File-{version}: {algorithm}").unwrap();
    writeln!(&mut *out, "Encryption: {encryption}").unwrap();
    writeln!(&mut *out, "Comment: {TEST_COMMENT}").unwrap();
    write_block(&mut out, "Public", &public);
    if encrypted && version == 3 {
        writeln!(&mut *out,"Key-Derivation: Argon2id\nArgon2-Memory: 64\nArgon2-Passes: 2\nArgon2-Parallelism: 1\nArgon2-Salt: {}",hex(&salt).as_str()).unwrap();
    }
    write_block(&mut out, "Private", &private);
    writeln!(&mut *out, "Private-MAC: {}", mac.as_str()).unwrap();
    out
}

#[derive(Clone, Copy)]
pub enum Ed25519SeedShape {
    HighBit,
    LowNonzero,
    LeadingZero,
}

pub fn ed25519_pair_with_shape(
    shape: Ed25519SeedShape,
) -> (Zeroizing<String>, Zeroizing<String>, Vec<u8>) {
    // Fresh random remaining bytes in all cases. Set only the boundary
    // shape to make this test deterministic without embedding any identity.
    let mut seed = Zeroizing::new(rand::random::<[u8; 32]>());
    match shape {
        Ed25519SeedShape::HighBit => seed[0] |= 0x80,
        Ed25519SeedShape::LowNonzero => seed[0] = (seed[0] & 0x3f) | 0x40,
        Ed25519SeedShape::LeadingZero => {
            seed[0] = 0;
            seed[1] &= 0x7f;
        }
    }
    let pair = ssh_key::private::Ed25519Keypair::from_seed(&seed);
    let key = PrivateKey::new(pair.into(), TEST_COMMENT).unwrap();
    (
        ppk(&key, 3, false),
        ppk(&key, 3, true),
        key.public_key().to_bytes().unwrap(),
    )
}

pub fn ed25519_pair() -> (Zeroizing<String>, Zeroizing<String>) {
    // Exercise genuine high-bit PuTTY encoding in the real SSH loopback
    // instead of selecting only keys whose signed mpint encodings agree.
    let (clear, encrypted, _) = ed25519_pair_with_shape(Ed25519SeedShape::HighBit);
    (clear, encrypted)
}

pub fn ecdsa(curve: EcdsaCurve) -> (Zeroizing<String>, Vec<u8>) {
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ecdsa { curve }).unwrap();
    (ppk(&key, 3, false), key.public_key().to_bytes().unwrap())
}
pub fn encrypted_rsa_v2() -> (Zeroizing<String>, Vec<u8>) {
    let pair = RsaKeypair::random(&mut rand::rng(), 2048).unwrap();
    let key = PrivateKey::new(pair.into(), TEST_COMMENT).unwrap();
    (ppk(&key, 2, true), key.public_key().to_bytes().unwrap())
}

/// Fresh 3072-bit clear RSA V2, matching the historical fixture's size.
pub fn clear_rsa_v2() -> (Zeroizing<String>, Vec<u8>) {
    let pair = RsaKeypair::random(&mut rand::rng(), 3072).unwrap();
    let key = PrivateKey::new(pair.into(), TEST_COMMENT).unwrap();
    (ppk(&key, 2, false), key.public_key().to_bytes().unwrap())
}
