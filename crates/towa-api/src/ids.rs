//! Opaque identifiers and secrets.

const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const SECRET_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

fn random(alphabet: &[u8], len: usize) -> String {
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        getrandom::fill(&mut buf).expect("the OS has randomness");
        for &b in &buf {
            // Rejection sampling keeps every character equally likely.
            let limit = 256 - 256 % alphabet.len();
            if (b as usize) < limit && out.len() < len {
                out.push(alphabet[b as usize % alphabet.len()] as char);
            }
        }
    }
    out
}

/// A new ID with a kind prefix, as `mch_1x2y...` (20 characters, 103 bits).
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", random(ALPHABET, 20))
}

/// A token secret: 43 alphanumeric characters (256 bits), no `_`.
pub fn new_secret() -> String {
    random(SECRET_ALPHABET, 43)
}

/// The SHA-256 of `s`, in hex.
pub fn sha256_hex(s: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_have_their_shape() {
        let id = new_id("mch");
        assert!(id.starts_with("mch_") && id.len() == 24, "{id}");
        let s = new_secret();
        assert_eq!(s.len(), 43);
        assert!(s.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(new_secret(), s);
    }
}
