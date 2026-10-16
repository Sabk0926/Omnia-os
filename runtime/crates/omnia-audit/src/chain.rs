//! The chaining rule, kept separate so it is easy to check on its own.
//!
//! An entry's hash is SHA-256 over the previous entry's hash, a newline, and
//! the entry's own body serialised as JSON. Changing any byte of any entry, or
//! removing one, breaks every hash after it.

use sha2::{Digest, Sha256};

/// The `prev` of the first entry: nothing came before it.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Hex SHA-256 of `prev`, a newline, then `body`.
pub fn hash_hex(prev: &str, body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev.as_bytes());
    hasher.update(b"\n");
    hasher.update(body);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_known_sha256() {
        // sha256("\n") with an empty prev, i.e. of the single byte 0x0a.
        assert_eq!(
            hash_hex("", b""),
            "01ba4719c80b6fe911b091a7c05124b64eeece964e09c058ef8f9805daca546b"
        );
    }

    #[test]
    fn the_previous_hash_is_part_of_the_input() {
        assert_ne!(hash_hex(GENESIS, b"x"), hash_hex("1", b"x"));
    }
}
