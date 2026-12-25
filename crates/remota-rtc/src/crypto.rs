//! Random bytes and the HMACs behind STUN integrity and SCTP cookies.

use hmac::digest::Output;
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::Sha256;

use crate::{Result, RtcError};

/// Fills `out` from the operating system's secure generator.
pub fn random_bytes(out: &mut [u8]) -> Result<()> {
    getrandom::fill(out).map_err(|e| RtcError(format!("secure random source failed: {e}")))
}

pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    mac::<Hmac<Sha1>>(key, data).into()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    mac::<Hmac<Sha256>>(key, data).into()
}

fn mac<M: Mac + KeyInit>(key: &[u8], data: &[u8]) -> Output<M> {
    // INFALLIBLE: HMAC accepts a key of any length (RFC 2104).
    let mut mac = <M as KeyInit>::new_from_slice(key).expect("HMAC key length");
    mac.update(data);
    mac.finalize().into_bytes()
}

#[cfg(test)]
pub fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_2202_and_4231() {
        let (key, data) = (b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hmac_sha1(key, data).to_vec(),
            hex("effcdf6ae5eb2fa2d27416d5f184df9c259a7c79")
        );
        assert_eq!(
            hmac_sha256(key, data).to_vec(),
            hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
        // A key longer than the block is hashed first.
        let data = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            hmac_sha1(&[0xaa; 80], data).to_vec(),
            hex("aa4ae5e15272d00e95705637ce8a3b55ed402112")
        );
        assert_eq!(
            hmac_sha256(&[0xaa; 131], data).to_vec(),
            hex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
        );
    }

    #[test]
    fn random_bytes_fills_the_buffer() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        random_bytes(&mut a).unwrap();
        random_bytes(&mut b).unwrap();
        assert_ne!(a, [0; 32]);
        assert_ne!(a, b);
        random_bytes(&mut []).unwrap();
    }
}
