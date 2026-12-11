//! Operations: images imported, committed and deleted.

use towa_node_proto::v1::{
    DesiredState, ErrorDetail, ErrorKind, Image, ImageState, Operation, OperationSpec,
    OperationState, Phase, Progress, event, operation, operation_spec,
};

use super::{Node, err, internal, now};

impl Node {
    // ---- operations ----

    pub fn start_operation(
        &self,
        id: String,
        spec: OperationSpec,
    ) -> Result<Operation, ErrorDetail> {
        if id.is_empty() || id.len() > 128 {
            return Err(err(
                ErrorKind::InvalidSpec,
                "the operation id must be 1 to 128 characters",
            ));
        }
        let mut st = self.state();
        if let Some(op) = st.store.operation(&id).map_err(internal)? {
            if op.spec.as_ref() == Some(&spec) {
                return Ok(op);
            }
            return Err(err(
                ErrorKind::AlreadyExists,
                "a different operation has this id",
            ));
        }
        let Some(kind) = spec.kind.as_ref() else {
            return Err(err(ErrorKind::InvalidSpec, "the operation kind is missing"));
        };
        let op = Operation {
            id: id.clone(),
            spec: Some(spec.clone()),
            state: OperationState::Pending as i32,
            created_at: Some(now()),
            ..Default::default()
        };
        let mut deleting = None;
        let mut committing = None;
        match kind {
            operation_spec::Kind::ImportImage(imp) => {
                if imp.image_id.is_empty() {
                    return Err(err(ErrorKind::InvalidSpec, "the image id is missing"));
                }
                let reference = match &imp.source {
                    Some(towa_node_proto::v1::import_image::Source::Oci(oci)) => &oci.reference,
                    None => return Err(err(ErrorKind::InvalidSpec, "the source is missing")),
                };
                if reference.is_empty() {
                    return Err(err(
                        ErrorKind::InvalidSpec,
                        "the image reference is missing",
                    ));
                }
                if st.store.image(&imp.image_id).map_err(internal)?.is_some()
                    || st.importing.contains(&imp.image_id)
                {
                    return Err(err(
                        ErrorKind::AlreadyExists,
                        "the node already has this image id",
                    ));
                }
            }
            operation_spec::Kind::CommitImage(c) => {
                if c.image_id.is_empty() || c.machine_id.is_empty() {
                    return Err(err(
                        ErrorKind::InvalidSpec,
                        "the image id and the machine id are needed",
                    ));
                }
                if st.store.image(&c.image_id).map_err(internal)?.is_some()
                    || st.importing.contains(&c.image_id)
                {
                    return Err(err(
                        ErrorKind::AlreadyExists,
                        "the node already has this image id",
                    ));
                }
                let record = st
                    .store
                    .machine(&c.machine_id)
                    .map_err(internal)?
                    .filter(|r| !r.deleted)
                    .ok_or_else(|| {
                        err(ErrorKind::MachineNotFound, "the node has no such machine")
                    })?;
                let status = st.statuses.get(&c.machine_id);
                let stopped = record.generation() == c.generation
                    && record.spec.desired() == DesiredState::Stopped
                    && status.is_some_and(|s| {
                        s.phase() == Phase::Stopped && s.observed_generation == c.generation
                    });
                if !stopped {
                    return Err(err(
                        ErrorKind::MachineNotStopped,
                        "the machine is not stopped at this generation",
                    )
                    .with("accepted_generation", record.generation().to_string()));
                }
                committing = Some((c.image_id.clone(), c.machine_id.clone()));
            }
            operation_spec::Kind::DeleteImage(del) => {
                let Some(mut img) = st.store.image(&del.image_id).map_err(internal)? else {
                    return Err(err(ErrorKind::ImageNotFound, "the node has no such image"));
                };
                img.state = ImageState::Deleting as i32;
                deleting = Some(img);
            }
        }
        let (r_op, r_img) = st
            .store
            .write(|tx| {
                let r_img = match &deleting {
                    Some(img) => {
                        tx.put_image(img)?;
                        Some(tx.bump())
                    }
                    None => None,
                };
                tx.put_operation(&op)?;
                Ok((tx.bump(), r_img))
            })
            .map_err(internal)?;
        if let (Some(r), Some(img)) = (r_img, deleting) {
            Self::emit(&mut st, r, event::Object::Image(img));
        }
        if let operation_spec::Kind::ImportImage(imp) = kind {
            st.importing.insert(imp.image_id.clone());
        }
        if let Some((image, machine)) = committing {
            st.importing.insert(image.clone());
            st.committing.insert(image, machine);
        }
        Self::emit(&mut st, r_op, event::Object::Operation(op.clone()));
        drop(st);
        self.spawn_operation(op.clone());
        Ok(op)
    }

    /// Writes an operation and reports it.
    fn save_operation(&self, op: &Operation, image: Option<ImageChange>) {
        let mut st = self.state();
        let result = st.store.write(|tx| {
            let r_img = match &image {
                Some(ImageChange::Put(img)) => {
                    tx.put_image(img)?;
                    Some(tx.bump())
                }
                Some(ImageChange::Remove(id)) => {
                    tx.remove_image(id)?;
                    Some(tx.bump())
                }
                None => None,
            };
            tx.put_operation(op)?;
            Ok((r_img, tx.bump()))
        });
        let (r_img, r_op) = match result {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return;
            }
        };
        match (r_img, image) {
            (Some(r), Some(ImageChange::Put(img))) => {
                Self::emit(&mut st, r, event::Object::Image(img))
            }
            (Some(r), Some(ImageChange::Remove(id))) => {
                Self::emit(&mut st, r, event::Object::ImageRemoved(id))
            }
            _ => {}
        }
        Self::emit(&mut st, r_op, event::Object::Operation(op.clone()));
    }

    pub(super) fn spawn_operation(&self, op: Operation) {
        let node = self.clone();
        self.spawn(async move { node.run_operation(op).await });
    }

    async fn run_operation(&self, mut op: Operation) {
        let Some(kind) = op.spec.as_ref().and_then(|s| s.kind.clone()) else {
            return;
        };
        op.state = OperationState::Running as i32;
        self.save_operation(&op, None);
        match kind {
            operation_spec::Kind::ImportImage(imp) => {
                let Some(towa_node_proto::v1::import_image::Source::Oci(oci)) = &imp.source else {
                    return;
                };
                let progress_op = op.clone();
                let node = self.clone();
                let progress = move |done: u64, total: u64| {
                    let mut p = progress_op.clone();
                    p.progress = Some(Progress {
                        done,
                        total,
                        unit: "bytes".into(),
                    });
                    node.save_operation(&p, None);
                };
                let result = self
                    .inner
                    .images
                    .import(&imp.image_id, oci, &progress)
                    .await;
                op.finished_at = Some(now());
                let change = match result {
                    Ok(imported) => {
                        let img = Image {
                            id: imp.image_id.clone(),
                            digest: imported.digest,
                            size_bytes: imported.size_bytes,
                            state: ImageState::Ready as i32,
                            created_at: op.finished_at,
                            user: imported.user,
                            guest_written: false,
                        };
                        op.state = OperationState::Succeeded as i32;
                        op.result = Some(operation::Result::Image(img.clone()));
                        Some(ImageChange::Put(img))
                    }
                    Err(f) => {
                        op.state = OperationState::Failed as i32;
                        op.error = Some(f.detail);
                        None
                    }
                };
                self.save_operation(&op, change);
                self.state().importing.remove(&imp.image_id);
                self.wake_all();
            }
            operation_spec::Kind::CommitImage(c) => {
                let (parent, class) = {
                    let st = self.state();
                    let record = st.store.machine(&c.machine_id).ok().flatten();
                    let parent = record
                        .as_ref()
                        .and_then(|r| st.store.image(&r.spec.image_id).ok().flatten());
                    (parent, record.map(|r| r.spec.runtime_class))
                };
                // Fails closed: a class or a parent the node cannot tell about (a class no longer
                // configured, a store that cannot be read) marks the image as a guest's.
                let guest_blocks = class
                    .and_then(|c| self.inner.runtimes.get(&c).map(|rt| rt.class()))
                    .is_none_or(|c| {
                        c.capabilities
                            .iter()
                            .any(|x| x == towa_node_proto::capability::CLASS_GUEST_BLOCKS)
                    });
                let result = self.inner.images.commit(&c.image_id, &c.machine_id).await;
                op.finished_at = Some(now());
                let change = match result {
                    Ok(made) => {
                        let img = Image {
                            id: c.image_id.clone(),
                            digest: made.digest,
                            size_bytes: made.size_bytes,
                            state: ImageState::Ready as i32,
                            created_at: op.finished_at,
                            // What the machine ran as by default, it still does.
                            user: parent.as_ref().map(|p| p.user.clone()).unwrap_or_default(),
                            guest_written: guest_blocks
                                || parent.as_ref().is_none_or(|p| p.guest_written),
                        };
                        op.state = OperationState::Succeeded as i32;
                        op.result = Some(operation::Result::Image(img.clone()));
                        Some(ImageChange::Put(img))
                    }
                    Err(f) => {
                        op.state = OperationState::Failed as i32;
                        op.error = Some(f.detail);
                        None
                    }
                };
                self.save_operation(&op, change);
                {
                    let mut st = self.state();
                    st.importing.remove(&c.image_id);
                    st.committing.remove(&c.image_id);
                }
                self.wake_all();
            }
            operation_spec::Kind::DeleteImage(del) => {
                loop {
                    let changed = self.inner.machines_changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    if !self.image_in_use(&del.image_id) {
                        break;
                    }
                    changed.await;
                }
                let image = self.state().store.image(&del.image_id).ok().flatten();
                let result = match &image {
                    Some(img) => self.inner.images.delete(img).await,
                    None => Ok(()),
                };
                op.finished_at = Some(now());
                let change = match result {
                    Ok(()) => {
                        op.state = OperationState::Succeeded as i32;
                        image.map(|_| ImageChange::Remove(del.image_id.clone()))
                    }
                    Err(f) => {
                        op.state = OperationState::Failed as i32;
                        op.error = Some(f.detail);
                        None
                    }
                };
                self.save_operation(&op, change);
            }
        }
    }

    fn image_in_use(&self, image_id: &str) -> bool {
        let st = self.state();
        st.store
            .machines()
            .map(|ms| ms.iter().any(|m| !m.deleted && m.spec.image_id == image_id))
            .unwrap_or(true)
    }
}

enum ImageChange {
    Put(Image),
    Remove(String),
}
