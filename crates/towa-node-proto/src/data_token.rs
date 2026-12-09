//! Data plane tokens: signed by towa-api, checked by towa-node without
//! asking towa-api (docs/design/machine-ops.md).
//!
//! `towa_dp_<claims>.<signature>`, both base64url without padding. The
//! signature (Ed25519) is over the claims' bytes as sent: they are checked
//! as they are, never re-encoded.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "towa_dp_";
const VERSION: u32 = 1;
/// How far apart the clocks of towa-api and towa-node may be.
pub const SKEW_MS: i64 = 30_000;

/// What a token allows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub v: u32,
    /// The Machine (its ID as towa-node knows it).
    pub machine: String,
    /// The node's `node_id`: a token for one node is no good on another.
    pub node: String,
    /// "exec" (exec and PTY sessions), "files".
    pub ops: Vec<String>,
    /// Until when a stream may be opened (ms since the epoch). Open streams
    /// are not cut when it passes.
    pub exp: i64,
    pub iat: i64,
    /// For audit: the API token that asked, and the principal behind it.
    pub token: String,
    pub authority: String,
}

impl Claims {
    pub fn new(machine: &str, node: &str, ops: &[&str], now_ms: i64, ttl_ms: i64) -> Self {
        Claims {
            v: VERSION,
            machine: machine.into(),
            node: node.into(),
            ops: ops.iter().map(|s| s.to_string()).collect(),
            exp: now_ms + ttl_ms,
            iat: now_ms,
            token: String::new(),
            authority: String::new(),
        }
    }
}

pub fn sign(key: &SigningKey, claims: &Claims) -> String {
    let body = serde_json::to_vec(claims).expect("claims serialize");
    let sig = key.sign(&body);
    format!(
        "{PREFIX}{}.{}",
        B64.encode(&body),
        B64.encode(sig.to_bytes())
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Malformed,
    BadSignature,
    Expired,
    OtherNode,
    OtherMachine,
    NotAllowed(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Malformed => write!(f, "not a data plane token"),
            Refusal::BadSignature => write!(f, "the token's signature is not valid"),
            Refusal::Expired => write!(f, "the token has expired"),
            Refusal::OtherNode => write!(f, "the token is for another node"),
            Refusal::OtherMachine => write!(f, "the token is for another machine"),
            Refusal::NotAllowed(op) => write!(f, "the token does not allow {op}"),
        }
    }
}

/// Checks `token` for `op` on `machine` of node `node`, against any of
/// `keys` (more than one while keys are changed).
pub fn verify(
    keys: &[VerifyingKey],
    token: &str,
    node: &str,
    machine: &str,
    op: &str,
    now_ms: i64,
) -> Result<Claims, Refusal> {
    let rest = token.strip_prefix(PREFIX).ok_or(Refusal::Malformed)?;
    let (body, sig) = rest.split_once('.').ok_or(Refusal::Malformed)?;
    let body = B64.decode(body).map_err(|_| Refusal::Malformed)?;
    let sig: [u8; 64] = B64
        .decode(sig)
        .map_err(|_| Refusal::Malformed)?
        .try_into()
        .map_err(|_| Refusal::Malformed)?;
    let sig = Signature::from_bytes(&sig);
    if !keys.iter().any(|k| k.verify_strict(&body, &sig).is_ok()) {
        return Err(Refusal::BadSignature);
    }
    let c: Claims = serde_json::from_slice(&body).map_err(|_| Refusal::Malformed)?;
    if c.v != VERSION {
        return Err(Refusal::Malformed);
    }
    if now_ms > c.exp + SKEW_MS {
        return Err(Refusal::Expired);
    }
    if c.node != node {
        return Err(Refusal::OtherNode);
    }
    if c.machine != machine {
        return Err(Refusal::OtherMachine);
    }
    if !c.ops.iter().any(|o| o == op) {
        return Err(Refusal::NotAllowed(op.into()));
    }
    Ok(c)
}

/// A verifying key as written in a config: base64url of its 32 bytes.
pub fn parse_public_key(s: &str) -> Option<VerifyingKey> {
    let b: [u8; 32] = B64.decode(s.trim()).ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&b).ok()
}

pub fn public_key_string(key: &VerifyingKey) -> String {
    B64.encode(key.to_bytes())
}

/// A signing key from its 32-byte seed, base64url (a key file's content).
pub fn parse_signing_key(s: &str) -> Option<SigningKey> {
    let b: [u8; 32] = B64.decode(s.trim()).ok()?.try_into().ok()?;
    Some(SigningKey::from_bytes(&b))
}

pub fn signing_key_string(key: &SigningKey) -> String {
    B64.encode(key.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_holds_only_for_what_it_says() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let other = SigningKey::from_bytes(&[8; 32]);
        let keys = [key.verifying_key()];
        let t = sign(&key, &Claims::new("m", "n", &["exec"], 1000, 60_000));
        assert!(verify(&keys, &t, "n", "m", "exec", 1000).is_ok());
        assert_eq!(
            verify(&keys, &t, "n", "m", "files", 1000),
            Err(Refusal::NotAllowed("files".into()))
        );
        assert_eq!(
            verify(&keys, &t, "x", "m", "exec", 1000),
            Err(Refusal::OtherNode)
        );
        assert_eq!(
            verify(&keys, &t, "n", "x", "exec", 1000),
            Err(Refusal::OtherMachine)
        );
        assert!(verify(&keys, &t, "n", "m", "exec", 61_000 + SKEW_MS).is_ok());
        assert_eq!(
            verify(&keys, &t, "n", "m", "exec", 61_001 + SKEW_MS),
            Err(Refusal::Expired)
        );
        // Another key's, or changed after signing.
        let forged = sign(&other, &Claims::new("m", "n", &["exec"], 1000, 60_000));
        assert_eq!(
            verify(&keys, &forged, "n", "m", "exec", 1000),
            Err(Refusal::BadSignature)
        );
        let (body, sig) = t.strip_prefix(PREFIX).unwrap().split_once('.').unwrap();
        let mut c: Claims = serde_json::from_slice(&B64.decode(body).unwrap()).unwrap();
        c.machine = "other".into();
        let changed = format!(
            "{PREFIX}{}.{sig}",
            B64.encode(serde_json::to_vec(&c).unwrap())
        );
        assert_eq!(
            verify(&keys, &changed, "n", "other", "exec", 1000),
            Err(Refusal::BadSignature)
        );
        assert_eq!(
            verify(&keys, "towa_dp_x", "n", "m", "exec", 1000),
            Err(Refusal::Malformed)
        );
        // Keys round-trip through their config form.
        let pk = parse_public_key(&public_key_string(&key.verifying_key())).unwrap();
        assert!(verify(&[pk], &t, "n", "m", "exec", 1000).is_ok());
        let sk = parse_signing_key(&signing_key_string(&key)).unwrap();
        assert_eq!(sk.to_bytes(), key.to_bytes());
    }
}
