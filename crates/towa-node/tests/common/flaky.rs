//! The fake runtime with failures the tests turn on: a guest that does not answer Configure
//! (its agent, or kanata behind it, is down) or cannot have its clock set, and a machine that
//! dies just before its end is watched.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use tonic::transport::Channel;
use towa_guest_proto::v1::{ConfigureRequest, ConfigureResponse};
use towa_node::runtime::fake::FakeRuntime;
use towa_node::runtime::{Failure, Net, Observed, Result, Runtime};
use towa_node_proto::v1::{ErrorKind, MachineSpec, RuntimeClass};

pub struct Flaky {
    pub inner: Arc<FakeRuntime>,
    configure_fails: AtomicBool,
    crash_when_watched: AtomicBool,
    notify_fails: AtomicUsize,
    guest_unreachable: AtomicBool,
}

impl Flaky {
    pub fn new(inner: Arc<FakeRuntime>) -> Self {
        Flaky {
            inner,
            configure_fails: AtomicBool::new(false),
            crash_when_watched: AtomicBool::new(false),
            notify_fails: AtomicUsize::new(0),
            guest_unreachable: AtomicBool::new(false),
        }
    }

    /// Configure fails as when the guest cannot read kanata's whoami.
    pub fn set_configure_fails(&self, fails: bool) {
        self.configure_fails.store(fails, Ordering::SeqCst);
    }

    /// The next machine whose end is watched dies just before (after its reconcile saw it
    /// running).
    pub fn crash_when_next_watched(&self) {
        self.crash_when_watched.store(true, Ordering::SeqCst);
    }

    /// The next `n` attempts to set a guest's clock fail.
    pub fn fail_notify_restored(&self, n: usize) {
        self.notify_fails.store(n, Ordering::SeqCst);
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
    async fn ended(&self, id: &str) -> Result<Option<towa_node::runtime::cgroup::Ended>> {
        if self.crash_when_watched.swap(false, Ordering::SeqCst) {
            self.inner.crash(id);
        }
        self.inner.ended(id).await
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
        let fails = self
            .notify_fails
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if fails.is_ok() {
            return Err(Failure::retry(
                ErrorKind::GuestUnreachable,
                "notify_restored: no answer",
            ));
        }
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
