//! Values towa-broker hands to kanata, sealed in the database (ADR 6).
//!
//! For now towa-api and towa-broker read the same symmetric keys from files. The first key
//! seals; every key opens, so a key can be replaced by putting the new one first. A sealed
//! value names the key that sealed it and is bound to the row it belongs to (the associated
//! data), so that it cannot be moved to another Credential.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hmac;
use sha2::{Digest, Sha256};

const VERSION: &str = "v1";
pub const KEY_LEN: usize = 32;

pub struct Vault {
    /// (key ID, key); the first seals.
    keys: Vec<(String, LessSafeKey)>,
    /// Fingerprints of values (`fingerprint`), from the first key.
    marks: hmac::Key,
    /// The source API's bindings (`binding`), from the first key.
    bindings: hmac::Key,
}

/// What the key of the source API's bindings is derived with (docs/design/broker-api.md):
/// another label, another binding for every assignment.
const BINDING_LABEL: &[u8] = b"towa source binding v1";

#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    Malformed,
    /// Sealed with a key this process does not have.
    UnknownKey(String),
    /// Not sealed for this row, or changed.
    Rejected,
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Malformed => write!(f, "not a sealed value"),
            OpenError::UnknownKey(k) => write!(f, "sealed with key {k}, which is not loaded"),
            OpenError::Rejected => write!(f, "the sealed value does not open"),
        }
    }
}

impl std::error::Error for OpenError {}

/// A key's ID: the start of its SHA-256, so that the files need no names of their own.
fn key_id(key: &[u8]) -> String {
    hex::encode(&Sha256::digest(key)[..8])
}

impl Vault {
    pub fn from_keys(keys: &[[u8; KEY_LEN]]) -> anyhow::Result<Vault> {
        anyhow::ensure!(!keys.is_empty(), "no credential keys");
        let keys_first = |k: &[[u8; KEY_LEN]]| k[0];
        let raw = keys;
        let keys = raw
            .iter()
            .map(|k| {
                let unbound = UnboundKey::new(&CHACHA20_POLY1305, k)
                    .map_err(|_| anyhow::anyhow!("a credential key of the wrong length"))?;
                Ok((key_id(k), LessSafeKey::new(unbound)))
            })
            .collect::<anyhow::Result<_>>()?;
        // Not the sealing key itself: one derived from it for this use only.
        let derived = Sha256::new_with_prefix(b"towa fingerprint\0")
            .chain_update(keys_first(raw))
            .finalize();
        let first = hmac::Key::new(hmac::HMAC_SHA256, &keys_first(raw));
        let bindings = hmac::sign(&first, BINDING_LABEL);
        Ok(Vault {
            keys,
            marks: hmac::Key::new(hmac::HMAC_SHA256, &derived),
            bindings: hmac::Key::new(hmac::HMAC_SHA256, bindings.as_ref()),
        })
    }

    /// Keys from files, each 32 bytes in hex on one line (`towa-api credential-keygen`).
    pub fn load(paths: &[std::path::PathBuf]) -> anyhow::Result<Vault> {
        let keys = paths
            .iter()
            .map(|p| {
                use std::os::unix::fs::PermissionsExt;
                let meta =
                    std::fs::metadata(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
                anyhow::ensure!(
                    meta.permissions().mode() & 0o077 == 0,
                    "{}: readable by others (chmod 600)",
                    p.display()
                );
                let text = std::fs::read_to_string(p)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
                parse_key(text.trim()).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Vault::from_keys(&keys)
    }

    /// A mark of a value that tells whether two requests sent the same one without letting
    /// anyone who reads the database but holds no key test guesses of it (idempotency).
    pub fn fingerprint(&self, data: &[u8]) -> String {
        hex::encode(hmac::sign(&self.marks, data).as_ref())
    }

    /// An opaque value that changes when any of `parts` does (the source API's binding):
    /// each part length-prefixed, so that no two lists of parts run together.
    pub fn binding(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut ctx = hmac::Context::with_key(&self.bindings);
        for p in parts {
            ctx.update(&(p.len() as u64).to_be_bytes());
            ctx.update(p);
        }
        ctx.sign().as_ref().to_vec()
    }

    pub fn seal(&self, aad: &str, plaintext: &[u8]) -> String {
        let (id, key) = &self.keys[0];
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).expect("the system's random numbers");
        let mut buf = plaintext.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .expect("a value under the AEAD's limit");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&buf);
        format!("{VERSION}.{id}.{}", hex::encode(out))
    }

    pub fn open(&self, aad: &str, sealed: &str) -> Result<Vec<u8>, OpenError> {
        let mut parts = sealed.split('.');
        let (Some(VERSION), Some(id), Some(body), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(OpenError::Malformed);
        };
        let key = self
            .keys
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, k)| k)
            .ok_or_else(|| OpenError::UnknownKey(id.to_owned()))?;
        let raw = hex::decode(body).map_err(|_| OpenError::Malformed)?;
        if raw.len() < NONCE_LEN {
            return Err(OpenError::Malformed);
        }
        let (nonce, ct) = raw.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| OpenError::Malformed)?;
        let mut buf = ct.to_vec();
        let plain = key
            .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut buf)
            .map_err(|_| OpenError::Rejected)?;
        Ok(plain.to_vec())
    }
}

pub fn parse_key(text: &str) -> anyhow::Result<[u8; KEY_LEN]> {
    let raw = hex::decode(text).map_err(|_| anyhow::anyhow!("a credential key is hex"))?;
    raw.try_into()
        .map_err(|_| anyhow::anyhow!("a credential key is {KEY_LEN} bytes"))
}

/// A new key, in the form `load` reads.
pub fn new_key() -> String {
    let mut k = [0u8; KEY_LEN];
    getrandom::fill(&mut k).expect("the system's random numbers");
    hex::encode(k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> [u8; KEY_LEN] {
        [b; KEY_LEN]
    }

    #[test]
    fn a_sealed_value_opens_only_for_its_row_and_with_its_key() {
        let v = Vault::from_keys(&[key(1)]).unwrap();
        let s = v.seal("crd_a", b"hunter2");
        assert_eq!(v.open("crd_a", &s).unwrap(), b"hunter2");
        assert_eq!(v.open("crd_b", &s), Err(OpenError::Rejected));
        let other = Vault::from_keys(&[key(2)]).unwrap();
        assert!(matches!(
            other.open("crd_a", &s),
            Err(OpenError::UnknownKey(_))
        ));
        // A new key first: new values use it, old ones still open.
        let rotated = Vault::from_keys(&[key(2), key(1)]).unwrap();
        assert_eq!(rotated.open("crd_a", &s).unwrap(), b"hunter2");
        let s2 = rotated.seal("crd_a", b"x");
        assert!(matches!(
            v.open("crd_a", &s2),
            Err(OpenError::UnknownKey(_))
        ));
        let mut tampered = s.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == '0' { '1' } else { '0' });
        assert_eq!(v.open("crd_a", &tampered), Err(OpenError::Rejected));
        assert_eq!(v.open("crd_a", "v1.x"), Err(OpenError::Malformed));
    }

    #[test]
    fn fingerprints_need_the_key() {
        let v = Vault::from_keys(&[key(1)]).unwrap();
        assert_eq!(v.fingerprint(b"x"), v.fingerprint(b"x"));
        assert_ne!(v.fingerprint(b"x"), v.fingerprint(b"y"));
        let w = Vault::from_keys(&[key(2)]).unwrap();
        assert_ne!(v.fingerprint(b"x"), w.fingerprint(b"x"));
        assert_ne!(v.fingerprint(b"x"), hex::encode(Sha256::digest(b"x")));
    }

    #[test]
    fn bindings_change_with_any_part_and_the_key() {
        let v = Vault::from_keys(&[key(1)]).unwrap();
        // The last part: the tree's list in its form (crate::sharing::canonical), empty when
        // personal.
        let b = v.binding(&[b"crd_a", b"mch_1", b"web.token", b""]);
        assert_eq!(b, v.binding(&[b"crd_a", b"mch_1", b"web.token", b""]));
        assert_eq!(b.len(), 32);
        let bob = crate::sharing::canonical_list(&["prn_bob".into()]);
        let carol = crate::sharing::canonical_list(&["prn_carol".into()]);
        for other in [
            [&b"crd_b"[..], b"mch_1", b"web.token", b""],
            [b"crd_a", b"mch_2", b"web.token", b""],
            [b"crd_a", b"mch_1", b"web.other", b""],
            [b"crd_a", b"mch_1", b"web.token", &bob],
            [b"crd_am", b"ch_1", b"web.token", b""],
        ] {
            assert_ne!(b, v.binding(&other), "{other:?}");
        }
        assert_ne!(
            v.binding(&[b"crd_a", b"mch_1", b"web.token", &bob]),
            v.binding(&[b"crd_a", b"mch_1", b"web.token", &carol])
        );
        let w = Vault::from_keys(&[key(2), key(1)]).unwrap();
        assert_ne!(b, w.binding(&[b"crd_a", b"mch_1", b"web.token", b""]));
        assert_ne!(
            v.binding(&[b"x"]),
            hex::decode(v.fingerprint(b"x")).unwrap()
        );
    }

    #[test]
    fn keys_from_text() {
        assert!(parse_key(&new_key()).is_ok());
        assert!(parse_key("abcd").is_err());
        assert!(parse_key("zz").is_err());
    }
}
