//! The node protocol's data messages to and from the guest protocol's.

use tonic::Status;
use towa_guest_proto::v1 as guest;
use towa_node_proto::v1::{
    ErrorDetail, ErrorKind, ExecExit, ExecInfo, ExecResponse, ExecStarted, FileInfo, Output,
    Resize, Signal, Tty, exec_exit, exec_request, exec_response,
};

/// A guest error as a node error. A status without a guest error means the
/// connection to the guest broke, most often because the machine stopped.
pub(super) fn from_guest(status: Status) -> Status {
    match guest::ErrorDetail::from_status(&status) {
        Some(d) => {
            let kind = match d.kind() {
                guest::ErrorKind::InvalidArgument => ErrorKind::InvalidArgument,
                guest::ErrorKind::ExecNotFound => ErrorKind::ExecNotFound,
                guest::ErrorKind::SpawnFailed => ErrorKind::SpawnFailed,
                guest::ErrorKind::ConnectionRefused => ErrorKind::ConnectionRefused,
                guest::ErrorKind::ConnectionReset => ErrorKind::ConnectionReset,
                guest::ErrorKind::Internal | guest::ErrorKind::Unspecified => ErrorKind::Internal,
            };
            let mut e = ErrorDetail::new(kind, d.message);
            e.metadata = d.metadata;
            e.into()
        }
        None => ErrorDetail::new(
            ErrorKind::GuestUnreachable,
            format!("the connection to the guest broke: {}", status.message()),
        )
        .into(),
    }
}

fn guest_tty(t: Tty) -> guest::Tty {
    guest::Tty {
        rows: t.rows,
        cols: t.cols,
        term: t.term,
    }
}

fn to_guest(msg: exec_request::Msg) -> guest::exec_request::Msg {
    use guest::exec_request::Msg as G;
    match msg {
        exec_request::Msg::Start(s) => G::Start(guest::ExecStart {
            argv: s.argv,
            env: s.env,
            cwd: s.cwd,
            user: s.user,
            tty: s.tty.map(guest_tty),
        }),
        exec_request::Msg::Attach(a) => G::Attach(guest::ExecAttach {
            exec_id: a.exec_id,
            stdout_offset: a.stdout_offset,
            stderr_offset: a.stderr_offset,
            tty: a.tty.map(guest_tty),
        }),
        exec_request::Msg::Stdin(d) => G::Stdin(d),
        exec_request::Msg::CloseStdin(_) => G::CloseStdin(guest::CloseStdin {}),
        exec_request::Msg::Signal(Signal { number }) => G::Signal(guest::Signal { number }),
        exec_request::Msg::Resize(Resize { rows, cols }) => G::Resize(guest::Resize { rows, cols }),
    }
}

pub(super) fn from_guest_exit(e: guest::ExecExit) -> ExecExit {
    ExecExit {
        status: e.status.map(|s| match s {
            guest::exec_exit::Status::Code(c) => exec_exit::Status::Code(c),
            guest::exec_exit::Status::Signal(s) => exec_exit::Status::Signal(s),
        }),
    }
}

pub(super) fn from_guest_exec_info(i: guest::ExecInfo) -> ExecInfo {
    ExecInfo {
        exec_id: i.exec_id,
        argv: i.argv,
        argv_truncated: i.argv_truncated,
        tty: i.tty,
        user: i.user,
        cwd: i.cwd,
        // The states are numbered alike in both protocols.
        state: i.state,
        exit: i.exit.map(from_guest_exit),
        started_ms: i.started_ms,
        stdout_end: i.stdout_end,
        stderr_end: i.stderr_end,
    }
}

pub(super) fn from_guest_response(r: guest::ExecResponse) -> Option<ExecResponse> {
    use guest::exec_response::Msg as G;
    let msg = match r.msg? {
        G::Started(s) => exec_response::Msg::Started(ExecStarted { exec_id: s.exec_id }),
        // The stream numbers are the same in both protocols.
        G::Output(o) => exec_response::Msg::Output(Output {
            stream: o.stream,
            offset: o.offset,
            data: o.data,
        }),
        G::Exit(e) => exec_response::Msg::Exit(from_guest_exit(e)),
    };
    Some(ExecResponse { msg: Some(msg) })
}

pub(super) fn guest_request(msg: exec_request::Msg) -> guest::ExecRequest {
    guest::ExecRequest {
        msg: Some(to_guest(msg)),
    }
}

pub(super) fn from_guest_info(i: guest::FileInfo) -> FileInfo {
    FileInfo {
        size: i.size,
        // The kinds are numbered alike in both protocols.
        kind: i.kind,
        mode: i.mode,
        uid: i.uid,
        gid: i.gid,
        mtime_ms: i.mtime_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use towa_node_proto::v1::{ExecState, FileKind, OutputStream};

    /// What the two protocols define apart but must agree on: the chunk bound, and the enums
    /// passed through by number.
    #[test]
    fn the_guest_and_node_protocols_agree() {
        assert_eq!(
            towa_guest_proto::PORT_DATA_MAX,
            towa_node_proto::PORT_DATA_MAX
        );
        for n in 0..8 {
            assert_eq!(
                guest::OutputStream::try_from(n).map(|v| v.as_str_name()),
                OutputStream::try_from(n).map(|v| v.as_str_name()),
                "output stream {n}"
            );
            assert_eq!(
                guest::FileKind::try_from(n).map(|v| v.as_str_name()),
                FileKind::try_from(n).map(|v| v.as_str_name()),
                "file kind {n}"
            );
            assert_eq!(
                guest::ExecState::try_from(n).map(|v| v.as_str_name()),
                ExecState::try_from(n).map(|v| v.as_str_name()),
                "exec state {n}"
            );
        }
    }

    /// Every guest error comes out as the node error of the same name (an unspecified one as
    /// internal).
    #[test]
    fn guest_errors_keep_their_kind() {
        for n in 0..16 {
            let Ok(kind) = guest::ErrorKind::try_from(n) else {
                continue;
            };
            let status = from_guest(guest::ErrorDetail::new(kind, "m").into());
            let got = ErrorDetail::from_status(&status).unwrap().kind();
            let want = match kind {
                guest::ErrorKind::Unspecified => ErrorKind::Internal,
                k => ErrorKind::from_str_name(k.as_str_name()).unwrap(),
            };
            assert_eq!(got, want, "{kind:?}");
        }
    }
}
