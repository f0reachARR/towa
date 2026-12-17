//! The guest's side of egress (docs/design/egress.md): the network device, DNS, kanata's CA in
//! the trust stores, and the client's placeholders read from kanata itself (towa-api never
//! relays them, ADR 2).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

/// Where the CA goes: the bundles of Debian, Alpine and Red Hat style images, and the directory
/// their update tools rebuild the bundle from (so a later rebuild in the image keeps it).
const BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];
const ANCHOR: &str = "/usr/local/share/ca-certificates/towa-egress.crt";
const BEGIN: &str = "# towa-egress: begin";
const END: &str = "# towa-egress: end";

fn io(what: &str, e: impl std::fmt::Display) -> String {
    format!("{what}: {e}")
}

// ---- the network device ----

fn ifreq(name: &str) -> libc::ifreq {
    // SAFETY: ifreq is plain data; all zeros is a valid value.
    let mut r: libc::ifreq = unsafe { std::mem::zeroed() };
    for (d, s) in r
        .ifr_name
        .iter_mut()
        .zip(name.bytes().take(libc::IFNAMSIZ - 1))
    {
        *d = s as libc::c_char;
    }
    r
}

fn sockaddr(ip: Ipv4Addr) -> libc::sockaddr {
    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(ip.octets()),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: sockaddr_in fits in sockaddr (both 16 bytes on Linux).
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(sin) }
}

struct Sock(i32);

impl Sock {
    fn new() -> Result<Sock, String> {
        // SAFETY: a new datagram socket for ioctls.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io("socket", std::io::Error::last_os_error()));
        }
        Ok(Sock(fd))
    }

    fn ioctl<T>(&self, what: &str, req: libc::c_ulong, arg: &mut T) -> Result<(), String> {
        // SAFETY: the request and argument type match at every call site.
        if unsafe { libc::ioctl(self.0, req as _, arg as *mut T) } < 0 {
            let e = std::io::Error::last_os_error();
            // A route or address that is already there is what we want.
            if e.raw_os_error() != Some(libc::EEXIST) {
                return Err(io(what, e));
            }
        }
        Ok(())
    }

    fn up(&self, name: &str) -> Result<(), String> {
        let mut r = ifreq(name);
        self.ioctl("SIOCGIFFLAGS", libc::SIOCGIFFLAGS, &mut r)?;
        // SAFETY: the union holds flags after SIOCGIFFLAGS.
        unsafe { r.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short };
        self.ioctl("SIOCSIFFLAGS", libc::SIOCSIFFLAGS, &mut r)
    }
}

impl Drop for Sock {
    fn drop(&mut self) {
        // SAFETY: our descriptor.
        unsafe { libc::close(self.0) };
    }
}

/// Brings the loopback up (a VM's kernel leaves it down).
pub fn loopback_up() -> Result<(), String> {
    Sock::new()?.up("lo")
}

/// Gives `dev` the address (`a.b.c.d/len`), the MTU and a default route through `gateway`, and
/// brings it and the loopback up.
pub fn configure_network(dev: &str, cidr: &str, gateway: &str, mtu: u32) -> Result<(), String> {
    let (addr, len) = cidr
        .split_once('/')
        .ok_or_else(|| format!("{cidr}: not a.b.c.d/len"))?;
    let addr: Ipv4Addr = addr.parse().map_err(|e| io(cidr, e))?;
    let len: u32 = len.parse().map_err(|e| io(cidr, e))?;
    if len > 32 {
        return Err(format!("{cidr}: the prefix is longer than 32"));
    }
    let mask = Ipv4Addr::from(if len == 0 { 0 } else { u32::MAX << (32 - len) });
    let gateway: Ipv4Addr = gateway.parse().map_err(|e| io(gateway, e))?;
    let s = Sock::new()?;
    s.up("lo")?;
    let mut r = ifreq(dev);
    r.ifr_ifru.ifru_addr = sockaddr(addr);
    s.ioctl("SIOCSIFADDR", libc::SIOCSIFADDR, &mut r)?;
    let mut r = ifreq(dev);
    r.ifr_ifru.ifru_netmask = sockaddr(mask);
    s.ioctl("SIOCSIFNETMASK", libc::SIOCSIFNETMASK, &mut r)?;
    if mtu > 0 {
        let mut r = ifreq(dev);
        r.ifr_ifru.ifru_mtu = mtu as i32;
        s.ioctl("SIOCSIFMTU", libc::SIOCSIFMTU, &mut r)?;
    }
    s.up(dev)?;
    // SAFETY: rtentry is plain data; all zeros is a valid value.
    let mut rt: libc::rtentry = unsafe { std::mem::zeroed() };
    rt.rt_dst = sockaddr(Ipv4Addr::UNSPECIFIED);
    rt.rt_genmask = sockaddr(Ipv4Addr::UNSPECIFIED);
    rt.rt_gateway = sockaddr(gateway);
    rt.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    s.ioctl("SIOCADDRT", libc::SIOCADDRT, &mut rt)
}

// ---- DNS and the CA ----

/// Writes `resolv.conf` (replacing a link, as systemd-resolved images have).
pub fn write_resolv(root: &Path, nameservers: &[String], search: &[String]) -> Result<(), String> {
    let mut text = String::from("# written by towa-guest-agent\n");
    for ns in nameservers {
        text.push_str(&format!("nameserver {ns}\n"));
    }
    if !search.is_empty() {
        text.push_str(&format!("search {}\n", search.join(" ")));
    }
    let path = root.join("etc/resolv.conf");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, text).map_err(|e| io(&path.display().to_string(), e))
}

/// `text` without the block a previous boot added.
fn without_block(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim_end() {
            BEGIN => inside = true,
            END => inside = false,
            _ if !inside => out.push_str(line),
            _ => {}
        }
    }
    out
}

/// Adds `pem` to every trust bundle the image has (once: the block of an earlier boot is
/// replaced), and as an anchor for the image's own update tool. Returns how many bundles.
pub fn install_ca(root: &Path, pem: &[u8]) -> Result<usize, String> {
    let pem = std::str::from_utf8(pem).map_err(|e| io("the CA", e))?;
    if !pem.contains("-----BEGIN CERTIFICATE-----") {
        return Err("the CA is not a PEM certificate".into());
    }
    let pem = pem.trim_end();
    let anchor = root.join(ANCHOR.trim_start_matches('/'));
    let anchor_text = format!("{pem}\n");
    // Every start sends the CA again: what already says it is left alone.
    if std::fs::read(&anchor).ok().as_deref() != Some(anchor_text.as_bytes())
        && let Some(dir) = anchor.parent()
        && std::fs::create_dir_all(dir).is_ok()
    {
        std::fs::write(&anchor, anchor_text).map_err(|e| io(ANCHOR, e))?;
    }
    let mut n = 0;
    for b in BUNDLES {
        let path = root.join(b.trim_start_matches('/'));
        // A link (Alpine's cert.pem) is followed: the bundle it names gets the block once.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let old = std::fs::read_to_string(&path).map_err(|e| io(b, e))?;
        let mut text = without_block(&old);
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("{BEGIN}\n{pem}\n{END}\n"));
        n += 1;
        if text == old {
            continue;
        }
        let tmp = path.with_extension("towa-tmp");
        std::fs::write(&tmp, text).map_err(|e| io(b, e))?;
        std::fs::rename(&tmp, &path).map_err(|e| io(b, e))?;
    }
    if n == 0 {
        // No bundle at all: make the Debian one, which most TLS stacks look for.
        let path = root.join(BUNDLES[0].trim_start_matches('/'));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| io(BUNDLES[0], e))?;
        }
        std::fs::write(&path, format!("{BEGIN}\n{pem}\n{END}\n")).map_err(|e| io(BUNDLES[0], e))?;
        n = 1;
    }
    Ok(n)
}

/// Takes out what `install_ca` added: the block from every bundle and the anchor.
pub fn remove_ca(root: &Path) -> Result<(), String> {
    let anchor = root.join(ANCHOR.trim_start_matches('/'));
    match std::fs::remove_file(&anchor) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(ANCHOR, e)),
    }
    for b in BUNDLES {
        let path = root.join(b.trim_start_matches('/'));
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let old = std::fs::read_to_string(&path).map_err(|e| io(b, e))?;
        let text = without_block(&old);
        if text == old {
            continue;
        }
        let tmp = path.with_extension("towa-tmp");
        std::fs::write(&tmp, text).map_err(|e| io(b, e))?;
        std::fs::rename(&tmp, &path).map_err(|e| io(b, e))?;
    }
    Ok(())
}

// ---- kanata's endpoints for the client ----

/// `GET http://<host><path>` through the network the client has, as kanata sees the client.
fn get(host: &str, path: &str) -> Result<serde_json::Value, String> {
    let addr = (host, 80)
        .to_socket_addrs()
        .map_err(|e| io(host, e))?
        .next()
        .ok_or_else(|| format!("{host}: no address"))?;
    let mut s =
        TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| io(host, e))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.set_write_timeout(Some(Duration::from_secs(10))).ok();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| io(host, e))?;
    let mut reply = Vec::new();
    s.take(1 << 20)
        .read_to_end(&mut reply)
        .map_err(|e| io(host, e))?;
    let reply = String::from_utf8_lossy(&reply);
    let (head, body) = reply
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("{host}{path}: not an HTTP answer"))?;
    let status = head.split(' ').nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!(
            "{host}{path}: {}",
            head.lines().next().unwrap_or("")
        ));
    }
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return Err(format!("{host}{path}: a chunked answer"));
    }
    serde_json::from_str(body).map_err(|e| io(&format!("{host}{path}"), e))
}

/// The environment variables a placeholder's slot asks for (`hints.env`): a list, or for slots
/// with fields an object of lists by field.
fn env_names(item: &serde_json::Value) -> Vec<String> {
    let env = &item["hints"]["env"];
    let names = match (item["field"].as_str(), env) {
        (None, serde_json::Value::Array(a)) => a.clone(),
        (Some(f), serde_json::Value::Object(o)) => o
            .get(f)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        _ => vec![],
    };
    names
        .iter()
        .filter_map(|n| n.as_str())
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .map(str::to_owned)
        .collect()
}

/// Who kanata says this machine is, and the placeholders as environment variables.
pub fn read_proxy(host: &str) -> Result<(String, HashMap<String, String>), String> {
    let whoami = get(host, "/v1/whoami")?;
    let client = whoami["client"]
        .as_str()
        .ok_or_else(|| format!("{host}/v1/whoami: no client"))?
        .to_owned();
    let list = get(host, "/v1/placeholders")?;
    let mut env = HashMap::new();
    for item in list["placeholders"].as_array().into_iter().flatten() {
        let Some(value) = item["placeholder"].as_str() else {
            continue;
        };
        for name in env_names(item) {
            env.insert(name, value.to_owned());
        }
    }
    Ok((client, env))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

    #[test]
    fn the_ca_is_added_once_to_each_bundle() {
        let root = std::env::temp_dir().join(format!("towa-ca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("etc/ssl/certs")).unwrap();
        std::fs::write(root.join("etc/ssl/certs/ca-certificates.crt"), "OTHER CA\n").unwrap();
        // Alpine's cert.pem is a link to the same bundle: left alone.
        std::os::unix::fs::symlink("certs/ca-certificates.crt", root.join("etc/ssl/cert.pem"))
            .unwrap();
        assert_eq!(install_ca(&root, PEM.as_bytes()).unwrap(), 1);
        use std::os::unix::fs::MetadataExt;
        let bundle = root.join("etc/ssl/certs/ca-certificates.crt");
        let ino = std::fs::metadata(&bundle).unwrap().ino();
        // Again (the next boot): still once, and not rewritten.
        assert_eq!(install_ca(&root, PEM.as_bytes()).unwrap(), 1);
        assert_eq!(std::fs::metadata(&bundle).unwrap().ino(), ino, "rewritten");
        let text = std::fs::read_to_string(root.join("etc/ssl/certs/ca-certificates.crt")).unwrap();
        assert!(text.starts_with("OTHER CA\n"), "{text}");
        assert_eq!(text.matches("BEGIN CERTIFICATE").count(), 1, "{text}");
        assert!(root.join(ANCHOR.trim_start_matches('/')).exists());
        assert!(install_ca(&root, b"not a cert").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn placeholders_become_the_variables_their_slots_name() {
        let plain = serde_json::json!({"placeholder": "ghp_x", "hints": {"env": ["GH_TOKEN", "GITHUB_TOKEN", "bad name"]}});
        assert_eq!(env_names(&plain), ["GH_TOKEN", "GITHUB_TOKEN"]);
        let field = serde_json::json!({"placeholder": "at", "field": "access_token", "hints": {"env": {"access_token": ["AT"]}}});
        assert_eq!(env_names(&field), ["AT"]);
        assert!(env_names(&serde_json::json!({"placeholder": "x"})).is_empty());
    }
}
