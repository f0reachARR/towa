//! What an image reference names, read the same way by towa-api (to check
//! the registry against its allowlist) and towa-node (to fetch it).
//!
//! Adapted from sandstorm `crates/sandstorm-core/src/node/images.rs`
//! (commit f9b5a4f, Apache-2.0; see NOTICE).

/// Where an image lives. What `docker pull` would make of the same string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    /// A tag or a digest.
    pub reference: String,
}

impl Reference {
    pub fn parse(image: &str) -> Option<Self> {
        let image = image.trim();
        if image.is_empty()
            || image.len() > 512
            || image.contains(|c: char| c.is_whitespace() || c.is_control())
            || image.contains("..")
        {
            return None;
        }
        let (first, rest) = image.split_once('/').unwrap_or(("", image));
        let names_a_registry = first.contains('.') || first.contains(':') || first == "localhost";
        let (registry, path) = if names_a_registry {
            (first.to_string(), rest.to_string())
        } else {
            ("registry-1.docker.io".to_string(), image.to_string())
        };
        if !is_host(&registry) {
            return None;
        }
        let registry = if registry == "docker.io" {
            "registry-1.docker.io".to_string()
        } else {
            registry
        };
        // A colon after the last slash is a tag; before it, a port.
        let (repository, reference) = if let Some((r, d)) = path.split_once('@') {
            (r.split(':').next().unwrap_or(r).to_string(), d.to_string())
        } else {
            match path.rsplit_once(':') {
                Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
                _ => (path.clone(), "latest".to_string()),
            }
        };
        if repository.is_empty() || reference.is_empty() {
            return None;
        }
        let repository = if registry == "registry-1.docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        Some(Self {
            registry,
            repository,
            reference,
        })
    }
}

/// `host` or `host:port`, nothing else: no user info, no empty port, so the
/// URL made from it goes to the host checked.
pub fn is_host(s: &str) -> bool {
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (s, None),
    };
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
        && port
            .is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
}
