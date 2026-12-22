//! Operations: images imported, committed and deleted.

use std::sync::Arc;

use towa_node_proto::v1::{
    CommitImage, DeleteImage, DesiredState, ErrorDetail, ErrorKind, Image, ImageState, ImportImage,
    Operation, OperationSpec, OperationState, Phase, Progress, event, operation, operation_spec,
};

use super::{Node, State, err, internal, now};
use crate::runtime::Failure;

impl Node {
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
        let found = self.store().operation(&id).map_err(internal)?;
        if let Some(op) = found {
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
            operation_spec::Kind::ImportImage(imp) => check_import(&st, imp)?,
            operation_spec::Kind::CommitImage(c) => {
                check_commit(&st, c)?;
                committing = Some((c.image_id.clone(), c.machine_id.clone()));
            }
            operation_spec::Kind::DeleteImage(del) => {
                let Some(mut img) = st.images.get(&del.image_id).cloned() else {
                    return Err(err(ErrorKind::ImageNotFound, "the node has no such image"));
                };
                img.state = ImageState::Deleting as i32;
                deleting = Some(img);
            }
        }
        let (r_op, r_img) = self
            .store()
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
            st.images.insert(img.id.clone(), img.clone());
            Self::emit(&mut st, r, event::Object::Image(img));
        }
        match kind {
            operation_spec::Kind::ImportImage(imp) => {
                st.importing.insert(imp.image_id.clone());
            }
            operation_spec::Kind::DeleteImage(del) => {
                *st.deleting.entry(del.image_id.clone()).or_default() += 1;
            }
            operation_spec::Kind::CommitImage(_) => {}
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

    /// Reports an operation's progress, without writing it.
    fn report_progress(&self, op: &Operation) {
        let mut st = self.state();
        let revision = match self.store().bump() {
            Ok(r) => r,
            Err(e) => {
                internal(e);
                return;
            }
        };
        st.progress.insert(op.id.clone(), op.clone());
        Self::emit(&mut st, revision, event::Object::Operation(op.clone()));
    }

    /// Writes an operation (with the change it made to an image) and reports it, on a
    /// blocking thread.
    async fn save_operation(&self, op: Operation, image: Option<ImageChange>) {
        self.blocking(move |n| n.save_operation_now(&op, image))
            .await;
    }

    fn save_operation_now(&self, op: &Operation, image: Option<ImageChange>) {
        let mut st = self.state();
        let image = match image {
            Some(ImageChange::DeletionEnded { image, id, removed }) => {
                let n = st.deleting.entry(id.clone()).or_default();
                *n = n.saturating_sub(1);
                let last = *n == 0;
                if last {
                    st.deleting.remove(&id);
                }
                match image {
                    Some(_) if removed => Some(ImageChange::Remove(id)),
                    // Still whole: machines may be declared on it again.
                    Some(mut img) if last => {
                        img.state = ImageState::Ready as i32;
                        Some(ImageChange::Put(img))
                    }
                    _ => None,
                }
            }
            other => other,
        };
        let result = self.store().write(|tx| {
            let r_img = match &image {
                Some(ImageChange::Put(img)) => {
                    tx.put_image(img)?;
                    Some(tx.bump())
                }
                Some(ImageChange::Remove(id)) => {
                    tx.remove_image(id)?;
                    Some(tx.bump())
                }
                Some(ImageChange::DeletionEnded { .. }) | None => None,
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
                st.images.insert(img.id.clone(), img.clone());
                Self::emit(&mut st, r, event::Object::Image(img))
            }
            (Some(r), Some(ImageChange::Remove(id))) => {
                st.images.remove(&id);
                Self::emit(&mut st, r, event::Object::ImageRemoved(id))
            }
            _ => {}
        }
        st.progress.remove(&op.id);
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
        // One begun before a restart goes on: what it made so far is there already.
        let begun = op.state() == OperationState::Running;
        op.state = OperationState::Running as i32;
        self.save_operation(op.clone(), None).await;
        match kind {
            operation_spec::Kind::ImportImage(imp) => self.import_image(op, &imp, begun).await,
            operation_spec::Kind::CommitImage(c) => self.commit_image(op, &c, begun).await,
            operation_spec::Kind::DeleteImage(del) => self.delete_image(op, &del).await,
        }
    }

    /// Imports an image from its registry; the machines waiting for it go on.
    async fn import_image(&self, mut op: Operation, imp: &ImportImage, begun: bool) {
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
            node.report_progress(&p);
        };
        let result = match self.room_for_image(begun).await {
            Ok(()) => {
                let images = &self.inner.images;
                images.import(&imp.image_id, oci, &progress).await
            }
            Err(f) => Err(f),
        };
        op.finished_at = Some(now());
        let change = match result {
            Ok(imported) => {
                let img = Image {
                    id: imp.image_id.clone(),
                    digest: imported.digest,
                    size_bytes: imported.size_bytes,
                    state: ImageState::Ready as i32,
                    created_at: op.finished_at,
                    // The override is this image's alone: the content's row keeps the config's
                    // user, so another import of the same content does not take it.
                    user: chosen_user(&imp.user, imported.user),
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
        self.save_operation(op, change).await;
        self.state().importing.remove(&imp.image_id);
        self.wake_for_image(&imp.image_id, None);
    }

    /// Fails while the storage takes no new image, unless the operation had begun.
    async fn room_for_image(&self, begun: bool) -> Result<(), Failure> {
        if begun {
            return Ok(());
        }
        self.check_storage().await
    }

    /// Makes an image of a stopped machine's disk.
    async fn commit_image(&self, mut op: Operation, c: &CommitImage, begun: bool) {
        let (parent, class) = {
            let st = self.state();
            let record = st.machines.get(&c.machine_id);
            let parent = record.and_then(|r| st.images.get(&r.spec.image_id).cloned());
            (parent, record.map(|r| r.spec.runtime_class.clone()))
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
        let result = match self.room_for_image(begun).await {
            Ok(()) => self.inner.images.commit(&c.image_id, &c.machine_id).await,
            Err(f) => Err(f),
        };
        op.finished_at = Some(now());
        let change = match result {
            Ok(made) => {
                let img = Image {
                    id: c.image_id.clone(),
                    digest: made.digest,
                    size_bytes: made.size_bytes,
                    state: ImageState::Ready as i32,
                    created_at: op.finished_at,
                    // What the machine ran as by default, it still does, unless the commit
                    // names another.
                    user: chosen_user(
                        &c.user,
                        parent.as_ref().map(|p| p.user.clone()).unwrap_or_default(),
                    ),
                    guest_written: guest_blocks || parent.as_ref().is_none_or(|p| p.guest_written),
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
        self.save_operation(op, change).await;
        {
            let mut st = self.state();
            st.importing.remove(&c.image_id);
            st.committing.remove(&c.image_id);
        }
        self.wake_for_image(&c.image_id, Some(&c.machine_id));
    }

    /// Deletes an image once no machine is declared on it, one deletion of it at a time. A
    /// failed deletion puts the image back to ready, unless another deletion of it is still to
    /// run.
    async fn delete_image(&self, mut op: Operation, del: &DeleteImage) {
        let turn = self
            .inner
            .image_deletions
            .lock()
            .unwrap()
            .entry(del.image_id.clone())
            .or_default()
            .clone();
        let guard = turn.lock().await;
        loop {
            let changed = self.inner.machines_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.image_in_use(&del.image_id) {
                break;
            }
            changed.await;
        }
        let image = self.state().images.get(&del.image_id).cloned();
        let result = match &image {
            Some(img) => self.inner.images.delete(img).await,
            None => Ok(()),
        };
        op.finished_at = Some(now());
        let removed = result.is_ok();
        match result {
            Ok(()) => op.state = OperationState::Succeeded as i32,
            Err(f) => {
                op.state = OperationState::Failed as i32;
                op.error = Some(f.detail);
            }
        }
        let change = ImageChange::DeletionEnded {
            image,
            id: del.image_id.clone(),
            removed,
        };
        self.save_operation(op, Some(change)).await;
        drop(guard);
        let mut turns = self.inner.image_deletions.lock().unwrap();
        // Ours and the map's: no other deletion of the image waits for its turn.
        if Arc::strong_count(&turn) == 2 {
            turns.remove(&del.image_id);
        }
    }

    fn image_in_use(&self, image_id: &str) -> bool {
        self.state()
            .machines
            .values()
            .any(|m| !m.deleted && m.spec.image_id == image_id)
    }
}

enum ImageChange {
    Put(Image),
    Remove(String),
    /// A DeleteImage ended (`removed` or failed): its count goes down, then the image is
    /// removed, or put back to ready if it failed and no other deletion of it is pending.
    /// Decided under the lock that writes it, so that a deletion started meanwhile keeps the
    /// image DELETING.
    DeletionEnded {
        image: Option<Image>,
        id: String,
        removed: bool,
    },
}

/// The user an operation named for its image, else `otherwise`.
fn chosen_user(named: &str, otherwise: String) -> String {
    if named.is_empty() {
        otherwise
    } else {
        named.to_owned()
    }
}

/// A user an operation names for its image: none, or one as images name them.
fn check_user(user: &str) -> Result<(), ErrorDetail> {
    if user.is_empty() || towa_node_proto::user_spec_ok(user) {
        return Ok(());
    }
    Err(err(
        ErrorKind::InvalidSpec,
        "the user must be name, uid, name:group or uid:gid",
    ))
}

/// An import's image id, source and user, and that the node has no image with the id yet.
fn check_import(st: &State, imp: &ImportImage) -> Result<(), ErrorDetail> {
    if imp.image_id.is_empty() {
        return Err(err(ErrorKind::InvalidSpec, "the image id is missing"));
    }
    check_user(&imp.user)?;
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
    if st.images.contains_key(&imp.image_id) || st.importing.contains(&imp.image_id) {
        return Err(err(
            ErrorKind::AlreadyExists,
            "the node already has this image id",
        ));
    }
    Ok(())
}

/// A commit's ids and user, a new image id, and a machine stopped at the generation committed.
fn check_commit(st: &State, c: &CommitImage) -> Result<(), ErrorDetail> {
    if c.image_id.is_empty() || c.machine_id.is_empty() {
        return Err(err(
            ErrorKind::InvalidSpec,
            "the image id and the machine id are needed",
        ));
    }
    check_user(&c.user)?;
    if st.images.contains_key(&c.image_id) || st.importing.contains(&c.image_id) {
        return Err(err(
            ErrorKind::AlreadyExists,
            "the node already has this image id",
        ));
    }
    let record = st
        .machines
        .get(&c.machine_id)
        .filter(|r| !r.deleted)
        .ok_or_else(|| err(ErrorKind::MachineNotFound, "the node has no such machine"))?;
    let status = st.statuses.get(&c.machine_id);
    let stopped = record.generation() == c.generation
        && record.spec.desired() == DesiredState::Stopped
        && status
            .is_some_and(|s| s.phase() == Phase::Stopped && s.observed_generation == c.generation);
    if !stopped {
        return Err(err(
            ErrorKind::MachineNotStopped,
            "the machine is not stopped at this generation",
        )
        .with("accepted_generation", record.generation().to_string()));
    }
    Ok(())
}
