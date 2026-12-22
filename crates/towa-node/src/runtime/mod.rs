//! What towa-node needs from a runtime class, and from the image store.
//!
//! The reconciler only talks to these traits. Firecracker (1a) and gVisor
//! (1b) implement [`Runtime`]; the fakes let the protocol be tested without
//! KVM.

pub mod beneath;
pub mod cgroup;
pub mod console;
pub mod disk;
#[cfg(feature = "fake")]
pub mod fake;
pub mod firecracker;
pub mod guest;
pub mod gvisor;
pub mod net;
pub mod oci;
pub mod suspend;
pub mod thin;
pub mod thin_images;

use async_trait::async_trait;
use towa_node_proto::v1::{ErrorDetail, ErrorKind, Image, MachineSpec, OciSource, RuntimeClass};

/// A mebibyte, in bytes.
pub const MIB: u64 = 1024 * 1024;

/// What actually exists for a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    /// Nothing: no disk, no process.
    Absent,
    /// The disk and the rest exist, nothing runs.
    Stopped,
    Running,
    /// Nothing runs, and an image of the machine as it ran is kept to restore it (stage 1f).
    Suspended,
}

/// A failure, with whether retrying can help.
#[derive(Clone, Debug)]
pub struct Failure {
    pub detail: ErrorDetail,
    /// Retrying will not help until the declaration changes.
    pub permanent: bool,
}

impl Failure {
    pub fn retry(kind: ErrorKind, message: impl Into<String>) -> Self {
        Failure {
            detail: ErrorDetail::new(kind, message),
            permanent: false,
        }
    }
    pub fn permanent(kind: ErrorKind, message: impl Into<String>) -> Self {
        Failure {
            detail: ErrorDetail::new(kind, message),
            permanent: true,
        }
    }
}

pub type Result<T> = std::result::Result<T, Failure>;

/// The machine's hostname: the declaration's, else one made from its id (machines declared
/// before towa-api sent one, or by a towa-api that does not).
pub fn hostname_of(spec: &MachineSpec) -> String {
    if spec.hostname.is_empty() {
        towa_node_proto::hostname_from(&spec.id)
    } else {
        spec.hostname.clone()
    }
}

/// What failed, in the warning of a runtime cleaning up after it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Attempt {
    Start,
    Restore,
}

impl Attempt {
    /// Logs what cleaning up after the attempt left failed: the attempt's own failure is
    /// what the caller returns.
    pub(crate) fn warn_if_failed(self, id: &str, cleanup: Result<()>) {
        if let Err(t) = cleanup {
            tracing::warn!(machine = %id, error = %t.detail.message, "cleaning up a failed {self}");
        }
    }
}

impl std::fmt::Display for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Attempt::Start => "start",
            Attempt::Restore => "restore",
        })
    }
}

#[async_trait]
pub trait Runtime: Send + Sync + 'static {
    fn class(&self) -> RuntimeClass;

    /// Looks at what exists. Called at every start to adopt machines that
    /// kept running while towa-node was down.
    async fn observe(&self, id: &str) -> Result<Observed>;

    /// Makes the machine exist, stopped: its disk from `image_id`, and the
    /// rest. Idempotent.
    async fn create(&self, spec: &MachineSpec) -> Result<()>;

    /// Starts a stopped machine with the resources in `spec`, and with `net` a network device
    /// that goes out through kanata (without it, none). Returns once the guest answers.
    async fn start(&self, spec: &MachineSpec, net: Option<&Net>) -> Result<()>;

    /// Sends the guest its configuration (Configure). The fake runtime answers for its guest,
    /// which shares the host's network.
    async fn configure(
        &self,
        id: &str,
        req: towa_guest_proto::v1::ConfigureRequest,
    ) -> Result<towa_guest_proto::v1::ConfigureResponse> {
        let ch = self.guest(id).await?;
        let mut client = towa_guest_proto::v1::guest_client::GuestClient::new(ch);
        let reply = tokio::time::timeout(std::time::Duration::from_secs(30), client.configure(req))
            .await
            .map_err(|_| {
                Failure::retry(
                    ErrorKind::GuestUnreachable,
                    "the guest did not configure in time",
                )
            })?;
        reply.map(|r| r.into_inner()).map_err(|s| {
            Failure::retry(
                ErrorKind::GuestUnreachable,
                format!("configure: {}", s.message()),
            )
        })
    }

    /// Whether the guest agent sets the guest's address and route itself (Configure's
    /// `network`). Not in gVisor, whose netstack takes them from the sandbox's netns.
    fn guest_sets_network(&self) -> bool {
        true
    }

    /// The guest's capabilities (Hello).
    async fn guest_capabilities(&self, id: &str) -> Result<Vec<String>> {
        let ch = self.guest(id).await?;
        let mut client = towa_guest_proto::v1::guest_client::GuestClient::new(ch);
        client
            .hello(towa_guest_proto::v1::HelloRequest::default())
            .await
            .map(|r| r.into_inner().capabilities)
            .map_err(|s| {
                Failure::retry(
                    ErrorKind::GuestUnreachable,
                    format!("hello: {}", s.message()),
                )
            })
    }

    /// Suspends a running machine: an image of it (memory and devices) is kept on the node, and
    /// nothing runs. A failure leaves it running. Only for a class with the `suspend` capability.
    async fn suspend(&self, id: &str) -> Result<()> {
        let _ = id;
        Err(Failure::permanent(
            ErrorKind::Unsupported,
            "this runtime class cannot suspend",
        ))
    }

    /// The fingerprint of the runtime that made a suspended machine's image; it restores only
    /// where `class().fingerprint` is the same. None if the machine is not suspended.
    async fn image_fingerprint(&self, id: &str) -> Result<Option<String>> {
        let _ = id;
        Ok(None)
    }

    /// Restores a suspended machine as it was, with `net` (the same address it had). Returns
    /// once the guest answers; the guest is told of it (NotifyRestored) by the caller.
    async fn restore(&self, spec: &MachineSpec, net: Option<&Net>) -> Result<()> {
        let _ = (spec, net);
        Err(Failure::permanent(
            ErrorKind::Unsupported,
            "this runtime class cannot restore",
        ))
    }

    /// Drops a suspended machine's image: the machine is then stopped. Idempotent.
    async fn discard(&self, id: &str) -> Result<()> {
        let _ = id;
        Ok(())
    }

    /// Tells the guest it was restored: it sets its clock to the host's.
    async fn notify_restored(&self, id: &str) -> Result<()> {
        let ch = self.guest(id).await?;
        let mut client = towa_guest_proto::v1::guest_client::GuestClient::new(ch);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let req = towa_guest_proto::v1::NotifyRestoredRequest {
            reason: towa_guest_proto::v1::RestoreReason::Resume as i32,
            wall_clock_unix_nanos: now,
        };
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.notify_restored(req),
        )
        .await
        .map_err(|_| Failure::retry(ErrorKind::GuestUnreachable, "notify_restored timed out"))?;
        reply.map(|_| ()).map_err(|s| {
            Failure::retry(
                ErrorKind::GuestUnreachable,
                format!("notify_restored: {}", s.message()),
            )
        })
    }

    /// Stops a running machine. Exec streams to it must end with the
    /// connection cut (GUEST_UNREACHABLE), not with an exit from the
    /// processes being killed: cut the guest connections first.
    async fn stop(&self, id: &str) -> Result<()>;

    /// Removes everything of a stopped machine. Idempotent.
    async fn delete(&self, id: &str) -> Result<()>;

    /// A new connection to towa-guest-agent in a running machine (vsock for
    /// Firecracker, a Unix socket for gVisor). The connection breaks when the
    /// machine stops.
    async fn guest(&self, id: &str) -> Result<tonic::transport::Channel>;

    /// What resolves once the running machine `id` has no process left: it died, or was
    /// stopped, suspended or deleted. Taken while it runs, it lets the caller learn of a death
    /// without asking `observe` again and again; taken when it no longer runs (it ended since
    /// it was seen running), it is already resolved. `None`: the machine is unknown, or the
    /// class cannot tell (the caller keeps observing).
    async fn ended(&self, id: &str) -> Result<Option<cgroup::Ended>> {
        let _ = id;
        Ok(None)
    }
}

/// A machine's network device that goes out through kanata.
#[derive(Debug, Clone)]
pub struct Net {
    pub addr: crate::egress::Address,
    /// The host side's name starts with this.
    pub link_prefix: String,
}

/// The result of importing an image.
pub struct Imported {
    pub digest: String,
    pub size_bytes: u64,
    /// The default user of exec, from the image's config. Empty: root.
    pub user: String,
}

#[async_trait]
pub trait ImageBackend: Send + Sync + 'static {
    /// Imports `source` as `image_id`. Reports progress through `progress`
    /// as (done, total) bytes. Idempotent for the same image id.
    async fn import(
        &self,
        image_id: &str,
        source: &OciSource,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Imported>;

    /// Makes `image_id` from the disk of the stopped machine `machine_id` (nothing may run on it
    /// meanwhile). Idempotent: an image already made is not made again. The digest and size
    /// only; the rest is the caller's.
    async fn commit(&self, image_id: &str, machine_id: &str) -> Result<Imported>;

    /// Removes an image no machine uses any more. Idempotent.
    async fn delete(&self, image: &Image) -> Result<()>;

    /// How full the storage that holds the images and the machines' disks is. None: the
    /// backend cannot tell.
    async fn storage_use(&self) -> Result<Option<StorageUse>> {
        Ok(None)
    }
}

/// How full a storage is: used and total, in units of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageUse {
    pub data: (u64, u64),
    pub metadata: (u64, u64),
    /// Whether it takes writes.
    pub writable: bool,
}
