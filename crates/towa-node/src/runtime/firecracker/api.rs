//! Firecracker's API, over its Unix socket, and the VM configured and booted through it.
//!
//! `api` is adapted from sandstorm `crates/sandstorm-core/src/node/firecracker.rs`
//! (commit f9b5a4f, Apache-2.0; see NOTICE).

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use towa_node_proto::v1::MachineSpec;

use super::{Firecracker, MIB};
use crate::runtime::Result;
use crate::runtime::disk::internal;

/// Firecracker's names for its VM's states (`GET /`, `PATCH /vm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VmState {
    NotStarted,
    Paused,
    Resumed,
}

impl VmState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            VmState::NotStarted => "Not started",
            VmState::Paused => "Paused",
            VmState::Resumed => "Resumed",
        }
    }
}

/// `PUT /snapshot/create`'s kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SnapshotType {
    Full,
    Diff,
}

impl SnapshotType {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            SnapshotType::Full => "Full",
            SnapshotType::Diff => "Diff",
        }
    }
}

/// One call to Firecracker's API over its Unix socket. Any status outside
/// 2xx is an error carrying Firecracker's own message.
pub(super) async fn api(sock: &Path, method: &str, path: &str, body: &Value) -> Result<String> {
    api_within(sock, method, path, body, Duration::from_secs(10)).await
}

/// `api` with its own deadline (writing a snapshot takes long).
pub(super) async fn api_within(
    sock: &Path,
    method: &str,
    path: &str,
    body: &Value,
    within: Duration,
) -> Result<String> {
    let call = async {
        let mut s = UnixStream::connect(sock)
            .await
            .map_err(|e| internal(format!("connecting to {}: {e}", sock.display())))?;
        // Firecracker refuses a GET with a body.
        let (body, head) = if method == "GET" {
            (
                Vec::new(),
                format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\n"
                ),
            )
        } else {
            let body = serde_json::to_vec(body).expect("JSON values serialize");
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            (body, head)
        };
        let io = |e: std::io::Error| internal(format!("{method} {path}: {e}"));
        s.write_all(head.as_bytes()).await.map_err(io)?;
        s.write_all(&body).await.map_err(io)?;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head_end, want) = loop {
            let n = s.read(&mut chunk).await.map_err(io)?;
            if n == 0 {
                return Err(internal(format!(
                    "{method} {path}: the connection closed before an answer"
                )));
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                break (i + 4, len);
            }
        };
        while buf.len() < head_end + want {
            let n = s.read(&mut chunk).await.map_err(io)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let status_line =
            String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == b'\r').unwrap_or(0)])
                .to_string();
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| {
                internal(format!(
                    "{method} {path}: unreadable status {status_line:?}"
                ))
            })?;
        let resp = String::from_utf8_lossy(&buf[head_end..]).to_string();
        if !(200..300).contains(&code) {
            return Err(internal(format!(
                "{method} {path} -> {code}: {}",
                resp.trim()
            )));
        }
        Ok(resp)
    };
    tokio::time::timeout(within, call)
        .await
        .map_err(|_| internal(format!("{method} {path}: no answer")))?
}

impl Firecracker {
    /// What Firecracker says of its VM (`Running`, `Paused`, `Not started`), if it answers.
    pub(super) async fn vm_state(&self, jail: &str) -> Option<String> {
        let info = tokio::time::timeout(
            Duration::from_secs(2),
            api(&self.sock(jail), "GET", "/", &json!({})),
        )
        .await
        .ok()?
        .ok()?;
        let v: Value = serde_json::from_str(&info).ok()?;
        v["state"].as_str().map(str::to_owned)
    }

    pub(super) async fn configure_and_boot(
        &self,
        sock: &Path,
        spec: &MachineSpec,
        net: bool,
    ) -> Result<()> {
        let res = spec.resources.unwrap_or_default();
        api(
            sock,
            "PUT",
            "/boot-source",
            &json!({
                "kernel_image_path": "/vmlinux",
                "initrd_path": "/initrd",
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init",
            }),
        )
        .await?;
        api(
            sock,
            "PUT",
            "/drives/vda",
            &json!({
                "drive_id": "vda",
                "path_on_host": "/disk",
                "is_root_device": false,
                "is_read_only": false,
                "io_engine": "Sync",
                "discard": true,
            }),
        )
        .await?;
        api(
            sock,
            "PUT",
            "/machine-config",
            &json!({
                "vcpu_count": res.vcpus.max(1),
                "mem_size_mib": res.memory_bytes / MIB,
                "track_dirty_pages": true,
            }),
        )
        .await?;
        api(sock, "PUT", "/entropy", &json!({})).await?;
        if net {
            api(
                sock,
                "PUT",
                "/network-interfaces/eth0",
                &json!({
                    "iface_id": "eth0",
                    "host_dev_name": crate::runtime::net::TAP,
                    "guest_mac": crate::runtime::net::GUEST_MAC,
                }),
            )
            .await?;
        }
        api(
            sock,
            "PUT",
            "/vsock",
            &json!({"guest_cid": 3, "uds_path": "/v.sock"}),
        )
        .await?;
        api(
            sock,
            "PUT",
            "/actions",
            &json!({"action_type": "InstanceStart"}),
        )
        .await?;
        Ok(())
    }
}
