//! What a suspend leaves to finish: a diff merged into the base, a VM left paused resumed.

use serde_json::json;

use super::api::{VmState, api};
use super::{DIFF, Firecracker, MEMORY};
use crate::runtime::Result;
use crate::runtime::disk::{internal, run};
use crate::runtime::suspend::Marker;

impl Firecracker {
    /// Merges a pending diff into the base memory. The VM is gone: the base is not mapped.
    /// Redoing it after a crash writes the same pages again.
    pub(super) async fn merge_diff(&self, id: &str) -> Result<()> {
        let dir = self.images.of(id);
        let Some(editor) = &self.cfg.snapshot_editor else {
            return Err(internal("a diff snapshot without snapshot-editor"));
        };
        let (memory, diff) = (dir.join(MEMORY), dir.join(DIFF));
        if diff.exists() {
            run(
                &editor.to_string_lossy(),
                &[
                    "edit-memory",
                    "rebase",
                    "--memory-path",
                    &memory.to_string_lossy(),
                    "--diff-path",
                    &diff.to_string_lossy(),
                ],
            )
            .await?;
        }
        self.images.commit(
            id,
            &Marker {
                fingerprint: self
                    .images
                    .marker(id)?
                    .map(|m| m.fingerprint)
                    .unwrap_or_default(),
                diff_pending: false,
            },
        )?;
        match std::fs::remove_file(&diff) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(internal(format!("removing {}: {e}", diff.display()))),
        }
    }

    /// Puts a paused VM back to running, after a suspend that did not finish, and drops what
    /// it left: the next suspend writes the whole memory again.
    pub(super) async fn resume_abandoned(&self, id: &str, jail: &str) -> Result<()> {
        tracing::warn!(machine = %id, "resuming a VM a suspend or restore left paused");
        self.images.remove(id)?;
        api(
            &self.sock(jail),
            "PATCH",
            "/vm",
            &json!({"state": VmState::Resumed.as_str()}),
        )
        .await
        .map(|_| ())
    }
}
