//! The self-signed ECDSA P-256 certificate each engine introduces itself with. Peers trust it
//! through the SHA-256 fingerprint in the SDP, so its names and dates carry no meaning.

use std::fmt::Write;

use dimpl::DtlsCertificate;
use dimpl::crypto::{Buf, CryptoProvider, HashAlgorithm, SignatureScheme};
use remota_core::brand;
use sha2::{Digest, Sha256};

use crate::{Result, RtcError};

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const UTF8_STRING: u8 = 0x0C;
const UTC_TIME: u8 = 0x17;
/// The explicit `[0]` tag around the version.
const VERSION: u8 = 0xA0;

const VERSION_3: &[u8] = &[INTEGER, 1, 2];
/// `commonName` (2.5.4.3).
const COMMON_NAME: &[u8] = &[0x06, 3, 0x55, 0x04, 0x03];
/// `ecdsa-with-SHA256` (1.2.840.10045.4.3.2).
const ECDSA_SHA256: &[u8] = &[
    SEQUENCE, 10, 0x06, 8, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02,
];
/// `ecPublicKey` (1.2.840.10045.2.1) on `prime256v1` (1.2.840.10045.3.1.7).
const P256_KEY: &[u8] = &[
    SEQUENCE, 19, 0x06, 7, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01, 0x06, 8, 0x2A, 0x86, 0x48,
    0xCE, 0x3D, 0x03, 0x01, 0x07,
];
const NOT_BEFORE: &[u8] = b"200101000000Z";
const NOT_AFTER: &[u8] = b"491231235959Z";

pub fn generate(provider: &CryptoProvider) -> Result<DtlsCertificate> {
    let failed = |e| RtcError(format!("DTLS certificate creation failed: {e}"));
    let keys = provider.key_provider;
    let pair = keys
        .generate_signing_key(SignatureScheme::ECDSA_SECP256R1_SHA256)
        .map_err(failed)?;

    let mut serial = [0; 8];
    crate::crypto::random_bytes(&mut serial)?;
    let tbs = to_be_signed(brand::APP_NAME, serial, &pair.public_key);
    let mut signature = Buf::new();
    keys.load_private_key(&pair.private_key)
        .and_then(|mut key| key.sign(&tbs, HashAlgorithm::SHA256, &mut signature))
        .map_err(failed)?;

    Ok(DtlsCertificate {
        certificate: der(
            SEQUENCE,
            &[&tbs, ECDSA_SHA256, &der(BIT_STRING, &[&[0], &signature])],
        ),
        private_key: pair.private_key.clone(),
    })
}

/// The `TBSCertificate`. The serial is adjusted to be a positive, canonical integer.
pub fn to_be_signed(name: &str, mut serial: [u8; 8], public_key: &[u8]) -> Vec<u8> {
    serial[0] = serial[0] & 0x7F | 1;
    let common_name = der(
        SEQUENCE,
        &[COMMON_NAME, &der(UTF8_STRING, &[name.as_bytes()])],
    );
    let name = der(SEQUENCE, &[&der(SET, &[&common_name])]);
    let validity = der(
        SEQUENCE,
        &[&der(UTC_TIME, &[NOT_BEFORE]), &der(UTC_TIME, &[NOT_AFTER])],
    );
    let key = der(SEQUENCE, &[P256_KEY, &der(BIT_STRING, &[&[0], public_key])]);
    der(
        SEQUENCE,
        &[
            &der(VERSION, &[VERSION_3]),
            &der(INTEGER, &[&serial]),
            ECDSA_SHA256,
            &name,
            &validity,
            &name,
            &key,
        ],
    )
}

fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = parts.iter().map(|part| part.len()).sum();
    let [.., high, low] = len.to_be_bytes();
    let mut out = match len {
        0..=0x7F => vec![tag, low],
        0x80..=0xFF => vec![tag, 0x81, low],
        _ => vec![tag, 0x82, high, low],
    };
    parts.iter().for_each(|part| out.extend_from_slice(part));
    out
}

/// `AB:CD:…`, as SDP writes a SHA-256 fingerprint.
pub fn fingerprint(certificate: &[u8]) -> String {
    let mut out = String::with_capacity(95);
    for (i, byte) in Sha256::digest(certificate).iter().enumerate() {
        let separator = if i == 0 { "" } else { ":" };
        // INFALLIBLE: writing to a String cannot fail.
        let _ = write!(out, "{separator}{byte:02X}");
    }
    out
}
