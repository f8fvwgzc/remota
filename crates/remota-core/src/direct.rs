//! LAN / VPN ("Direct") mode configuration and its six-character access code.

use serde_json::{Value, json};

use crate::brand;
use crate::json::{self as object, Object};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectNetworkConfig {
    pub enabled: bool,
    pub port: u16,
    pub token: String,
}

impl Default for DirectNetworkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: brand::DEFAULT_DIRECT_PORT,
            token: String::new(),
        }
    }
}

/// Crockford base32: no I, L, O or U, so a code read aloud or off a screen is unambiguous.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const SHORT_TOKEN_LENGTH: usize = 6;

impl DirectNetworkConfig {
    pub fn is_valid_port(port: i64) -> bool {
        (1024..=65535).contains(&port)
            && port != i64::from(brand::LOCAL_PORT)
            && port != i64::from(brand::REMOTE_PORT)
    }

    pub fn to_value(&self) -> Value {
        json!({ "enabled": self.enabled, "port": self.port, "token": self.token })
    }

    pub fn from_object(o: &Object) -> Option<Self> {
        Some(Self {
            enabled: object::bool(o, "enabled")?,
            port: u16::try_from(object::int(o, "port")?).ok()?,
            token: object::string(o, "token")?.to_owned(),
        })
    }

    pub fn generate_token() -> crate::Result<String> {
        let mut bytes = [0u8; SHORT_TOKEN_LENGTH];
        getrandom::fill(&mut bytes)
            .map_err(|e| crate::PlatformError::internal(format!("No secure random source: {e}")))?;
        // 32 symbols divide 256 evenly, so masking keeps every symbol equally likely.
        Ok(bytes
            .iter()
            .map(|b| char::from(ALPHABET[usize::from(b & 31)]))
            .collect())
    }

    pub fn is_short_token(token: &str) -> bool {
        token.len() == SHORT_TOKEN_LENGTH && token.bytes().all(|b| ALPHABET.contains(&b))
    }

    /// Undoes the ways people retype a code: case, spaces, dashes, and O/I/L for 0/1/1.
    pub fn normalize_short_candidate(candidate: &str) -> String {
        let bytes = candidate
            .bytes()
            .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'-'))
            .map(|b| match b.to_ascii_uppercase() {
                b'O' => b'0',
                b'I' | b'L' => b'1',
                other => other,
            })
            .collect::<Vec<_>>();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn token_matches(candidate: &str, expected: &str) -> bool {
        if Self::is_short_token(expected) {
            constant_time_eq(&Self::normalize_short_candidate(candidate), expected)
        } else {
            constant_time_eq(candidate, expected)
        }
    }
}

/// Compares without an early exit. Empty strings never match, so an unset secret admits nobody.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_short_tokens() {
        for _ in 0..200 {
            assert!(DirectNetworkConfig::is_short_token(
                &DirectNetworkConfig::generate_token().unwrap()
            ));
        }
    }

    #[test]
    fn retyped_codes_still_match() {
        for typed in ["A10B2C", "a1o b2c", "aI0-b2c", " alo\tb2c\n"] {
            assert!(
                DirectNetworkConfig::token_matches(typed, "A10B2C"),
                "{typed:?}"
            );
        }
        assert!(!DirectNetworkConfig::token_matches("A10B2D", "A10B2C"));
    }

    #[test]
    fn long_tokens_match_exactly_and_empty_never_matches() {
        assert!(DirectNetworkConfig::token_matches(
            "long-Token",
            "long-Token"
        ));
        assert!(!DirectNetworkConfig::token_matches(
            "long-token",
            "long-Token"
        ));
        assert!(!DirectNetworkConfig::token_matches("", ""));
    }

    #[test]
    fn reserved_ports_are_refused() {
        assert!(DirectNetworkConfig::is_valid_port(7444));
        for port in [0, 80, 1023, 7443, 17581, 65536, -1] {
            assert!(!DirectNetworkConfig::is_valid_port(port), "{port}");
        }
    }
}
