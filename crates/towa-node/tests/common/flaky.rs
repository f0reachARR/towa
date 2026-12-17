//! The fake runtime with failures the tests turn on: a guest that does not answer Configure
//! (its agent, or kanata behind it, is down).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tonic::transport::Channel;
use towa_guest_proto::v1::{ConfigureRequest, ConfigureResponse};
use towa_node::runtime::fake::FakeRuntime;
use towa_node::runtime::{Failure, Net, Observed, Result, Runtime};
use towa_node_proto::v1::{ErrorKind, MachineSpec, RuntimeClass};

pub struct Flaky {
    pub inner: Arc<FakeRuntime>,
    configure_fails: AtomicBool,
    guest_unreachable: AtomicBool,
}

impl Flaky {
    pub fn new(inner: Arc<FakeRuntime>) -> Self {
        Flaky {
            inner,
            configure_fails: AtomicBool::new(false),
            guest_unreachable: AtomicBool::new(false),
        }
    }

    /// Configure fails as when the guest cannot read kanata's whoami.
    pub fn set_configure_fails(&self, fails: bool) {
        self.configure_fails.store(fails, Ordering::SeqCst);
    }

    /// New connections to guests fail (a guest agent that stopped answering).
    pub fn set_guest_unreachable(&self, unreachable: bool) {
        self.guest_unreachable.store(unreachable, Ordering::SeqCst);
    }
}

#[async_trait]
impl Runtime for Flaky {
    fn class(&self) -> RuntimeClass {
        self.inner.class()
    }
    async fn observe(&self, id: &str) -> Result<Observed> {
        self.inner.observe(id).await
    }
    async fn create(&self, spec: &MachineSpec) -> Result<()> {
        self.inner.create(spec).await
    }
    async fn start(&self, spec: &MachineSpec, net: Option<&Net>) -> Result<()> {
        self.inner.start(spec, net).await
    }
    async fn configure(&self, id: &str, req: ConfigureRequest) -> Result<ConfigureResponse> {
        if self.configure_fails.load(Ordering::SeqCst) {
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "configure: kanata did not answer whoami",
            ));
        }
        self.inner.configure(id, req).await
    }
    fn guest_sets_network(&self) -> bool {
        self.inner.guest_sets_network()
    }
    async fn guest_capabilities(&self, id: &str) -> Result<Vec<String>> {
        self.inner.guest_capabilities(id).await
    }
    async fn suspend(&self, id: &str) -> Result<()> {
        self.inner.suspend(id).await
    }
    async fn image_fingerprint(&self, id: &str) -> Result<Option<String>> {
        self.inner.image_fingerprint(id).await
    }
    async fn restore(&self, spec: &MachineSpec, net: Option<&Net>) -> Result<()> {
        self.inner.restore(spec, net).await
    }
    async fn discard(&self, id: &str) -> Result<()> {
        self.inner.discard(id).await
    }
    async fn notify_restored(&self, id: &str) -> Result<()> {
        self.inner.notify_restored(id).await
    }
    async fn stop(&self, id: &str) -> Result<()> {
        self.inner.stop(id).await
    }
    async fn delete(&self, id: &str) -> Result<()> {
        self.inner.delete(id).await
    }
    async fn guest(&self, id: &str) -> Result<Channel> {
        if self.guest_unreachable.load(Ordering::SeqCst) {
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "the guest does not answer",
            ));
        }
        self.inner.guest(id).await
    }
}
