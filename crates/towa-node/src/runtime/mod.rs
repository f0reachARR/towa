//! What towa-node needs from a runtime class, and from the image store.
//!
//! The reconciler only talks to these traits. Firecracker (1a) and gVisor
//! (1b) implement [`Runtime`]; the fakes let the protocol be tested without
//! KVM.

pub mod console;
pub mod disk;
#[cfg(feature = "fake")]
pub mod fake;
pub mod firecracker;
pub mod gvisor;
pub mod oci;
pub mod thin;
pub mod thin_images;

use async_trait::async_trait;
use towa_node_proto::v1::{ErrorDetail, ErrorKind, Image, MachineSpec, OciSource, RuntimeClass};

/// What actually exists for a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    /// Nothing: no disk, no process.
    Absent,
    /// The disk and the rest exist, nothing runs.
    Stopped,
    Running,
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

#[async_trait]
pub trait Runtime: Send + Sync + 'static {
    fn class(&self) -> RuntimeClass;

    /// Looks at what exists. Called at every start to adopt machines that
    /// kept running while towa-node was down.
    async fn observe(&self, id: &str) -> Result<Observed>;

    /// Makes the machine exist, stopped: its disk from `image_id`, and the
    /// rest. Idempotent.
    async fn create(&self, spec: &MachineSpec) -> Result<()>;

    /// Starts a stopped machine with the resources and network in `spec`.
    /// Returns once the guest answers.
    async fn start(&self, spec: &MachineSpec) -> Result<()>;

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

    /// Removes an image no machine uses any more. Idempotent.
    async fn delete(&self, image: &Image) -> Result<()>;
}
