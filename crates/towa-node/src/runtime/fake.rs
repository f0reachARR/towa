//! In-memory runtime and image store for protocol tests.
//!
//! The state lives in the fake, not in towa-node, so a test can drop a node
//! and start a new one on the same fake to play a towa-node restart while the
//! machines keep running.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use towa_node_proto::v1::{ErrorKind, Image, MachineSpec, OciSource, RuntimeClass};

use super::{Failure, ImageBackend, Imported, Observed, Result, Runtime};

#[derive(Default)]
pub struct FakeRuntime {
    name: String,
    machines: Mutex<HashMap<String, Observed>>,
    /// Fail the next `start` calls with this.
    fail_start: Mutex<Vec<Failure>>,
    /// The spec of the last start of each machine.
    started_with: Mutex<HashMap<String, MachineSpec>>,
    starts: std::sync::atomic::AtomicUsize,
}

impl FakeRuntime {
    pub fn new(name: &str) -> Self {
        FakeRuntime {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn observed(&self, id: &str) -> Observed {
        *self
            .machines
            .lock()
            .unwrap()
            .get(id)
            .unwrap_or(&Observed::Absent)
    }

    pub fn fail_next_start(&self, failure: Failure) {
        self.fail_start.lock().unwrap().push(failure);
    }

    /// How many times any machine was started.
    pub fn starts(&self) -> usize {
        self.starts.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn started_with(&self, id: &str) -> Option<MachineSpec> {
        self.started_with.lock().unwrap().get(id).cloned()
    }

    /// Plays a machine dying behind towa-node's back.
    pub fn crash(&self, id: &str) {
        if let Some(o) = self.machines.lock().unwrap().get_mut(id) {
            *o = Observed::Stopped;
        }
    }
}

#[async_trait]
impl Runtime for FakeRuntime {
    fn class(&self) -> RuntimeClass {
        RuntimeClass {
            name: self.name.clone(),
            capabilities: vec![],
            fingerprint: format!("fake-{}", self.name),
        }
    }

    async fn observe(&self, id: &str) -> Result<Observed> {
        Ok(self.observed(id))
    }

    async fn create(&self, spec: &MachineSpec) -> Result<()> {
        self.machines
            .lock()
            .unwrap()
            .entry(spec.id.clone())
            .or_insert(Observed::Stopped);
        Ok(())
    }

    async fn start(&self, spec: &MachineSpec) -> Result<()> {
        if let Some(f) = self.fail_start.lock().unwrap().pop() {
            return Err(f);
        }
        let mut m = self.machines.lock().unwrap();
        match m.get_mut(&spec.id) {
            Some(o) => *o = Observed::Running,
            None => {
                return Err(Failure::retry(ErrorKind::Internal, "start before create"));
            }
        }
        self.started_with
            .lock()
            .unwrap()
            .insert(spec.id.clone(), spec.clone());
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<()> {
        if let Some(o) = self.machines.lock().unwrap().get_mut(id) {
            *o = Observed::Stopped;
        }
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let mut m = self.machines.lock().unwrap();
        if m.get(id) == Some(&Observed::Running) {
            return Err(Failure::retry(ErrorKind::Internal, "delete while running"));
        }
        m.remove(id);
        Ok(())
    }
}

#[derive(Default)]
pub struct FakeImages {
    images: Mutex<HashMap<String, String>>,
    /// Hold imports until released, to observe RUNNING operations.
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl FakeImages {
    pub fn new() -> Self {
        Self::default()
    }

    /// While the guard lives, imports wait.
    pub async fn hold(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate.clone().lock_owned().await
    }

    pub fn has(&self, image_id: &str) -> bool {
        self.images.lock().unwrap().contains_key(image_id)
    }
}

#[async_trait]
impl ImageBackend for FakeImages {
    async fn import(
        &self,
        image_id: &str,
        source: &OciSource,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> Result<Imported> {
        if source.reference.contains("missing") {
            return Err(Failure::permanent(
                ErrorKind::SourceUnavailable,
                format!("{} not found", source.reference),
            ));
        }
        progress(0, 100);
        let _g = self.gate.lock().await;
        progress(100, 100);
        self.images
            .lock()
            .unwrap()
            .insert(image_id.into(), source.reference.clone());
        Ok(Imported {
            digest: format!("fake:{}", source.reference),
            size_bytes: 100,
        })
    }

    async fn delete(&self, image: &Image) -> Result<()> {
        self.images.lock().unwrap().remove(&image.id);
        Ok(())
    }
}
