//! The network of a machine that goes out through kanata (docs/design/egress.md): its netns
//! reaches the host by a veth pair, and the guest's fixed address is SNATed there to the
//! machine's source address, which kanata knows the machine by.
//!
//! ```text
//! guest 172.31.255.2 ── tap0 / gv0 172.31.255.1 ┐ netns: SNAT to 10.77.x.2
//!                                    up0 10.77.x.2 ── <prefix><n> 10.77.x.1 (host)
//! ```
//!
//! Machines without egress keep an empty netns (`check_devices` with no devices).

use std::path::Path;

use towa_node_proto::v1::ErrorKind;

use super::disk::{internal, run};
use super::{Failure, Result};
use crate::egress::{Address, GUEST_CIDR, GUEST_GATEWAY, GUEST_NET};

/// The host side's name: `<prefix><index in hex>`, at most 15 bytes.
pub fn host_link(prefix: &str, addr: Address) -> String {
    format!("{prefix}{:x}", addr.index)
}

/// The netns side of the pair.
const UPLINK: &str = "up0";
/// The guest's side in a Firecracker netns.
pub const TAP: &str = "tap0";
/// The netns side of the pair to a gVisor sandbox's own netns.
const GV_LINK: &str = "gv0";
pub const GUEST_MAC: &str = "06:00:ac:1f:ff:02";
/// The gateway's MAC address (the host side of the guest's link), the same at every start: a
/// restored guest still has it in its neighbour table, and a new one would leave the guest
/// sending to the old until the entry goes stale.
pub const GATEWAY_MAC: &str = "06:00:ac:1f:ff:01";

fn unhealthy(m: String) -> Failure {
    Failure::retry(ErrorKind::NodeUnhealthy, m)
}

fn netns_exists(ns: &str) -> bool {
    Path::new("/var/run/netns").join(ns).exists()
}

/// The links of a netns, without the loopback.
async fn links(ns: &str) -> Result<Vec<String>> {
    let out = run("ip", &["-n", ns, "-o", "link", "show"]).await?;
    Ok(out
        .lines()
        .filter_map(|l| l.split(':').nth(1))
        .map(|n| n.trim().split('@').next().unwrap_or("").to_owned())
        .filter(|n| !n.is_empty() && n != "lo")
        .collect())
}

/// Isolation, checked at every start: the netns has exactly `want` besides the loopback.
pub async fn check_devices(ns: &str, want: &[&str]) -> Result<()> {
    let mut have = links(ns).await?;
    have.sort();
    let mut want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    want.sort();
    if have != want {
        return Err(unhealthy(format!(
            "netns {ns} has [{}], not [{}]",
            have.join(", "),
            want.join(", ")
        )));
    }
    Ok(())
}

/// Runs `ip` commands (one per line, without the `ip`) in one `ip -batch -`, in netns `ns`
/// when given: one process, where each command would be one. The first that fails stops it.
async fn ip_batch(ns: Option<&str>, lines: &[String]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new("ip");
    if let Some(ns) = ns {
        cmd.args(["-n", ns]);
    }
    let mut ip = cmd
        .args(["-batch", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| internal(format!("ip: {e}")))?;
    let mut stdin = ip.stdin.take().expect("piped");
    let script = lines.join("\n") + "\n";
    let written = stdin.write_all(script.as_bytes()).await;
    drop(stdin);
    let done = tokio::time::timeout(std::time::Duration::from_secs(60), ip.wait_with_output())
        .await
        .map_err(|_| internal("ip -batch: no answer"))?
        .map_err(|e| internal(format!("ip: {e}")))?;
    if !done.status.success() || written.is_err() {
        return Err(internal(format!(
            "ip{} -batch [{}]: {}",
            ns.map(|n| format!(" -n {n}")).unwrap_or_default(),
            lines.join("; "),
            String::from_utf8_lossy(&done.stderr).trim()
        )));
    }
    Ok(())
}

/// The uplink and the SNAT of a machine's netns (made already, empty but for `lo`), with
/// `devices`: the commands, in the netns, that make the guest's side.
async fn uplink(ns: &str, prefix: &str, addr: Address, devices: Vec<String>) -> Result<()> {
    let host = host_link(prefix, addr);
    if host.len() > 15 {
        return Err(Failure::permanent(
            ErrorKind::InvalidSpec,
            format!("{host}: interface names are at most 15 bytes (shorten the prefix)"),
        ));
    }
    // A pair left by an earlier start goes first (its netns is gone, or this one). Alone: in a
    // batch, its failure would stop the rest.
    let _ = run("ip", &["link", "del", &host]).await;
    ip_batch(
        None,
        &[
            format!("link add {host} type veth peer name {UPLINK} netns {ns}"),
            format!("addr add {}/30 dev {host}", addr.host()),
        ],
    )
    .await?;
    // No IPv6 on the host side: kanata's rules drop it, and no address to reach. Before the
    // link is up, which would give it one.
    let _ = std::fs::write(format!("/proc/sys/net/ipv6/conf/{host}/disable_ipv6"), "1");
    run("ip", &["link", "set", &host, "up"]).await?;
    let mut inside = vec![
        "link set lo up".to_owned(),
        format!("addr add {}/30 dev {UPLINK}", addr.source()),
        format!("link set {UPLINK} up"),
        format!("route add default via {}", addr.host()),
    ];
    inside.extend(devices);
    ip_batch(Some(ns), &inside).await?;
    run(
        "ip",
        &[
            "netns",
            "exec",
            ns,
            "sysctl",
            "-qw",
            "net.ipv4.ip_forward=1",
        ],
    )
    .await?;
    let src = addr.source().to_string();
    let rules = format!(
        // Replaced whole: a netns kept across a stop and start has the table already.
        // Forwarded: the guest's address out of the uplink, and the replies. A guest that sends
        // with another source (another machine's, say) is dropped here, before kanata would
        // take it for that machine (kanata's "trusting source addresses").
        "table ip towa\n\
         delete table ip towa\n\
         table ip towa {{\n\
         \x20 chain guest {{ type filter hook forward priority filter; policy drop;\n\
         \x20   iifname \"{UPLINK}\" ct state established,related accept\n\
         \x20   oifname \"{UPLINK}\" ip saddr {GUEST_NET} accept\n\
         \x20 }}\n\
         \x20 chain post {{ type nat hook postrouting priority srcnat; policy accept;\n\
         \x20   ip saddr {GUEST_NET} oifname \"{UPLINK}\" snat to {src}\n\
         \x20 }}\n\
         }}\n"
    );
    nft_load(Some(ns), rules.as_bytes())
        .await
        .map_err(unhealthy)
}

/// A Firecracker machine's network: the uplink, and a tap owned by the jailed user. The netns
/// is checked to hold nothing but `lo` before (by the caller) and exactly these after.
pub async fn attach_firecracker(ns: &str, prefix: &str, addr: Address, uid: u32) -> Result<()> {
    let tap = vec![
        format!("tuntap add {TAP} mode tap user {uid}"),
        format!("link set {TAP} address {GATEWAY_MAC}"),
        format!("addr add {GUEST_GATEWAY}/24 dev {TAP}"),
        format!("link set {TAP} up"),
    ];
    uplink(ns, prefix, addr, tap).await?;
    check_devices(ns, &[UPLINK, TAP]).await
}

/// The netns a gVisor sandbox runs in, inside the machine's netns: runsc takes its `eth0` into
/// the sandbox's own network stack.
pub fn sandbox_netns(ns: &str) -> String {
    format!("{ns}-g")
}

/// A gVisor machine's network: the uplink, and the sandbox's netns with `eth0` at the guest's
/// fixed address. The machine's netns is made here.
pub async fn attach_gvisor(ns: &str, prefix: &str, addr: Address) -> Result<()> {
    detach(ns).await?;
    // Each alone: `netns add` unshares the netns of the `ip` that runs it, so in a batch
    // what followed would run in the new netns.
    run("ip", &["netns", "add", ns]).await?;
    let inner = sandbox_netns(ns);
    run("ip", &["netns", "add", &inner]).await?;
    let pair = vec![
        format!("link add {GV_LINK} type veth peer name eth0 netns {inner}"),
        format!("link set {GV_LINK} address {GATEWAY_MAC}"),
        format!("addr add {GUEST_GATEWAY}/24 dev {GV_LINK}"),
        format!("link set {GV_LINK} up"),
    ];
    uplink(ns, prefix, addr, pair).await?;
    ip_batch(
        Some(&inner),
        &[
            "link set lo up".to_owned(),
            format!("link set eth0 address {GUEST_MAC}"),
            format!("addr add {GUEST_CIDR} dev eth0"),
            "link set eth0 up".to_owned(),
            format!("route add default via {GUEST_GATEWAY}"),
        ],
    )
    .await?;
    check_devices(ns, &[UPLINK, GV_LINK]).await?;
    check_devices(&inner, &["eth0"]).await
}

/// Removes a machine's netns (and with it the pair to the host) and a sandbox's inner one.
pub async fn detach(ns: &str) -> Result<()> {
    let inner = sandbox_netns(ns);
    if netns_exists(&inner) {
        run("ip", &["netns", "del", &inner]).await?;
    }
    if netns_exists(ns) {
        run("ip", &["netns", "del", ns]).await?;
    }
    Ok(())
}

/// The host's rules for the machines' links (`<prefix>*`), checked at every start of a machine
/// with egress: kanata's interception (from `kanata nft-rules`) and towa's own table, which
/// drops whatever the machines' links would forward, so that traffic kanata does not take
/// is dropped, not sent out.
pub fn towa_rules(table: &str, prefix: &str, kanata_ports: &[u16]) -> String {
    let ports = kanata_ports
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "table inet {table}\n\
         delete table inet {table}\n\
         table inet {table} {{\n\
         \x20 chain input {{ type filter hook input priority filter - 1; policy accept;\n\
         \x20   iifname \"{prefix}*\" ct state established,related accept\n\
         \x20   iifname \"{prefix}*\" meta l4proto {{ tcp, udp }} th dport {{ {ports} }} accept\n\
         \x20   iifname \"{prefix}*\" counter drop\n\
         \x20 }}\n\
         \x20 chain forward {{ type filter hook forward priority filter - 1; policy accept;\n\
         \x20   iifname \"{prefix}*\" counter drop\n\
         \x20   oifname \"{prefix}*\" ct state established,related accept\n\
         \x20   oifname \"{prefix}*\" counter drop\n\
         \x20 }}\n\
         }}\n"
    )
}

/// Loads the host's rules for the machines' links: kanata's interception (`kanata nft-rules`
/// for the links `<prefix>*`), then towa's table (`inet <table>`), which drops whatever kanata
/// does not take. Returns the tables a start checks for.
///
/// Docker's FORWARD policy needs nothing: the machines' traffic ends on the host (kanata's
/// listeners), never forwarded.
pub async fn load_host_rules(
    kanata: &std::path::Path,
    settings: &std::path::Path,
    prefix: &str,
    kanata_ports: &[u16],
    table: &str,
) -> std::result::Result<Vec<String>, String> {
    let out = tokio::process::Command::new(kanata)
        .args(["nft-rules", "-s"])
        .arg(settings)
        .args(["--interface", &format!("{prefix}*")])
        .output()
        .await
        .map_err(|e| format!("{}: {e}", kanata.display()))?;
    if !out.status.success() {
        return Err(format!(
            "kanata nft-rules: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let ours = towa_rules(table, prefix, kanata_ports);
    nft_load(None, &out.stdout).await?;
    nft_load(None, ours.as_bytes()).await?;
    Ok(vec!["inet kanata".into(), format!("inet {table}")])
}

/// Loads a ruleset with `nft -f -` (in a netns when given). On the command line nft takes
/// commands (`add table ...`), not a ruleset in the file syntax.
async fn nft_load(ns: Option<&str>, rules: &[u8]) -> std::result::Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = match ns {
        Some(ns) => {
            let mut c = tokio::process::Command::new("ip");
            c.args(["netns", "exec", ns, "nft"]);
            c
        }
        None => tokio::process::Command::new("nft"),
    };
    let mut nft = cmd
        .args(["-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("nft: {e}"))?;
    let mut stdin = nft.stdin.take().expect("piped");
    stdin
        .write_all(rules)
        .await
        .map_err(|e| format!("nft: {e}"))?;
    drop(stdin);
    let done = nft
        .wait_with_output()
        .await
        .map_err(|e| format!("nft: {e}"))?;
    if !done.status.success() {
        return Err(format!(
            "nft: {}",
            String::from_utf8_lossy(&done.stderr).trim()
        ));
    }
    Ok(())
}

/// Whether a table is loaded.
pub async fn has_table(family_table: &str) -> bool {
    let mut parts = family_table.split_whitespace();
    let (Some(family), Some(table)) = (parts.next(), parts.next()) else {
        return false;
    };
    run("nft", &["list", "table", family, table]).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_rules() {
        assert_eq!(host_link("tw", Address { index: 0x3fff }), "tw3fff");
        let r = towa_rules("towa-egress", "tw", &[8000, 8053]);
        assert!(r.contains("iifname \"tw*\" counter drop"), "{r}");
        assert!(r.contains("th dport { 8000, 8053 } accept"), "{r}");
    }

    #[tokio::test]
    async fn a_batch_runs_its_lines_and_fails_on_one() {
        if std::process::Command::new("ip").arg("-V").output().is_err() {
            return;
        }
        ip_batch(None, &["link show lo".into(), "addr show lo".into()])
            .await
            .unwrap();
        let e = ip_batch(
            None,
            &["link show lo".into(), "link show towa-none0".into()],
        )
        .await
        .unwrap_err();
        assert!(
            e.detail.message.contains("towa-none0"),
            "{}",
            e.detail.message
        );
    }
}
