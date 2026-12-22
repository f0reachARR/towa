//! The room left in the node's storage (ADR 1): full storage stops every machine's writes, so
//! what would fill it further is refused while little is left. Machines are still stopped,
//! started, restored and deleted then.

use towa_node_proto::v1::{ErrorKind, StorageStatus, event};

use super::status::node_status;
use super::{Node, internal};
use crate::runtime::{Failure, StorageUse};

/// What is reported of `u` when new work needs `min_free` percent free.
fn status(u: &StorageUse, min_free: u32) -> StorageStatus {
    let percent = |(used, total): (u64, u64)| {
        (u128::from(used) * 100)
            .checked_div(u128::from(total))
            .unwrap_or(0) as u32
    };
    let enough = |(used, total): (u64, u64)| {
        u128::from(total.saturating_sub(used)) * 100 >= u128::from(total) * u128::from(min_free)
    };
    StorageStatus {
        data_used_percent: percent(u.data),
        metadata_used_percent: percent(u.metadata),
        writable: u.writable,
        accepting: u.writable && enough(u.data) && enough(u.metadata),
    }
}

impl Node {
    /// Reads the storage's use and reports it if it changed (by a percent at least). None: the
    /// backend cannot tell.
    async fn read_storage(&self) -> Result<Option<StorageStatus>, Failure> {
        let Some(u) = self.inner.images.storage_use().await? else {
            return Ok(None);
        };
        let now = status(&u, self.inner.config.min_free_percent);
        let mut st = self.state();
        if st.storage != Some(now) {
            let was = st.storage.is_none_or(|s| s.accepting);
            if was && !now.accepting {
                tracing::warn!(status = ?now, "the node's storage is low: no new machines, images or suspends");
            } else if !was && now.accepting {
                tracing::info!(status = ?now, "the node's storage has room again");
            }
            let revision = self.store().bump();
            match revision {
                Ok(r) => {
                    st.storage = Some(now);
                    let node = node_status(&st, &self.inner.config);
                    Self::emit(&mut st, r, event::Object::Node(node));
                }
                // Told at the next reading.
                Err(e) => {
                    internal(e);
                }
            }
        }
        Ok(Some(now))
    }

    /// Fails while the storage is not to be filled further: before a machine's disk or an image
    /// is made, and before a suspend.
    pub(super) async fn check_storage(&self) -> Result<(), Failure> {
        match self.read_storage().await? {
            Some(s) if !s.writable => Err(Failure::retry(
                ErrorKind::NodeUnhealthy,
                "the node's storage does not take writes",
            )),
            // No figures: towa-api tells every change of the text as an event.
            Some(s) if !s.accepting => Err(Failure::retry(
                ErrorKind::NoCapacity,
                "the node's storage is almost full",
            )),
            _ => Ok(()),
        }
    }

    /// Reads the storage's use now and then: running machines fill it too.
    pub(super) async fn watch_storage(self) {
        loop {
            if let Err(f) = self.read_storage().await {
                tracing::warn!(error = %f.detail.message, "reading the storage's use");
            }
            tokio::time::sleep(self.inner.config.storage_poll).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_takes_new_work_while_enough_of_both_is_free() {
        let of = |data, metadata, writable| {
            let u = StorageUse {
                data,
                metadata,
                writable,
            };
            status(&u, 10)
        };
        assert!(of((90, 100), (90, 100), true).accepting);
        assert!(!of((901, 1000), (0, 100), true).accepting);
        assert!(!of((0, 100), (91, 100), true).accepting, "metadata counts");
        assert!(!of((0, 100), (0, 100), false).accepting);
        let s = of((33, 200), (120, 4096), true);
        assert_eq!((s.data_used_percent, s.metadata_used_percent), (16, 2));
        // Sizes a multiplication in 64 bits would not hold.
        assert!(!of((u64::MAX, u64::MAX), (0, 1), true).accepting);
    }
}
