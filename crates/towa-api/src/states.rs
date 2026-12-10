//! A machine's desired state and the phase its node reports, as kept in the database.

crate::str_enum! {
    /// What the node does when a suspended machine's image cannot be restored (another runtime
    /// version, say): `restore_policy`.
    pub enum RestorePolicy {
        /// The restore fails and the image stays.
        Require = "require",
        /// The machine boots afresh from its disk; `machine.cold_booted` says so.
        ColdBoot = "cold_boot",
    }
}

impl RestorePolicy {
    pub fn proto(self) -> towa_node_proto::v1::RestorePolicy {
        match self {
            RestorePolicy::Require => towa_node_proto::v1::RestorePolicy::Require,
            RestorePolicy::ColdBoot => towa_node_proto::v1::RestorePolicy::ColdBoot,
        }
    }
}

crate::str_enum! {
    /// What a machine is asked to be (`desired_state`).
    pub enum Desired {
        Running = "running",
        Stopped = "stopped",
        /// Stage 1f: on a runtime class that reports `suspend`.
        Suspended = "suspended",
        Deleted = "deleted",
    }
}

impl Desired {
    pub fn proto(self) -> towa_node_proto::v1::DesiredState {
        use towa_node_proto::v1::DesiredState;
        match self {
            Desired::Running => DesiredState::Running,
            Desired::Stopped => DesiredState::Stopped,
            Desired::Suspended => DesiredState::Suspended,
            Desired::Deleted => DesiredState::Deleted,
        }
    }
}

crate::str_enum! {
    /// What the node last reported of a machine (`observed.phase`).
    pub enum Phase {
        /// Not reported yet.
        Pending = "pending",
        Absent = "absent",
        Running = "running",
        Stopped = "stopped",
        Suspended = "suspended",
        Deleted = "deleted",
        Unknown = "unknown",
    }
}

impl From<towa_node_proto::v1::Phase> for Phase {
    fn from(p: towa_node_proto::v1::Phase) -> Self {
        use towa_node_proto::v1::Phase as P;
        match p {
            P::Absent => Phase::Absent,
            P::Running => Phase::Running,
            P::Stopped => Phase::Stopped,
            P::Suspended => Phase::Suspended,
            P::Deleted => Phase::Deleted,
            P::Unspecified => Phase::Unknown,
        }
    }
}

crate::str_enum! {
    /// An image's state.
    pub enum ImageState {
        Importing = "importing",
        Ready = "ready",
        Failed = "failed",
        Deleting = "deleting",
        Deleted = "deleted",
    }
}

crate::str_enum! {
    /// What an operation does.
    pub enum OperationKind {
        ImportImage = "import_image",
        DeleteImage = "delete_image",
        /// Stage 1g: an image from a stopped machine's disk.
        CommitImage = "commit_image",
    }
}

crate::str_enum! {
    /// An operation's state.
    pub enum OperationState {
        Pending = "pending",
        Succeeded = "succeeded",
        Failed = "failed",
    }
}
