//! Into a machine: the CLI gets a token from towa-api, then talks to the
//! node's data plane directly (docs/design/machine-ops.md).

use std::io::{IsTerminal, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::sync::Arc;

use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, mpsc};
use tonic::transport::Channel;
use towa_client::data::{self as client, Header, Listed, WriteError, status_text};
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    CloseStdin, ExecRequest, ExecState, OutputStream, Resize, StatFileRequest, Tty, exec_exit,
    exec_request, exec_response,
};

pub use towa_client::data::Access;

use crate::term;

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("towa: {e}");
    std::process::exit(1);
}

/// A data plane refusal: its text is the guest's or node's, escaped for the terminal.
fn status(s: tonic::Status) -> ! {
    fail(term::text(&status_text(&s)))
}

async fn connect(a: &Access) -> DataClient<Channel> {
    DataClient::connect(a.endpoint.clone())
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", term::word(&a.endpoint))))
}

/// The terminal in raw mode while this lives.
struct Raw {
    fd: i32,
    saved: libc::termios,
}

impl Raw {
    fn enter() -> Option<Raw> {
        let fd = std::io::stdin().as_raw_fd();
        // SAFETY: tcgetattr and tcsetattr fill and read a termios we own.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) != 0 {
                return None;
            }
            let saved = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(fd, libc::TCSANOW, &t);
            Some(Raw { fd, saved })
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved) };
    }
}

fn term_size() -> Tty {
    // SAFETY: TIOCGWINSZ fills a winsize we own.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe { libc::ioctl(std::io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
    Tty {
        rows: if ws.ws_row == 0 { 24 } else { ws.ws_row as u32 },
        cols: if ws.ws_col == 0 { 80 } else { ws.ws_col as u32 },
        term: std::env::var("TERM").unwrap_or_default(),
    }
}

/// Ctrl-]: leaves a PTY session running and says how to come back.
const DETACH: u8 = 0x1d;

/// Where an exec's output has been read to, to come back to it.
struct Position {
    exec_id: String,
    stdout: u64,
    stderr: u64,
}

impl Position {
    /// Writes an output message where it belongs and moves on past it (the offset is the
    /// guest's: arithmetic on it saturates).
    fn output(&mut self, stream: OutputStream, offset: u64, data: &[u8]) {
        fn put(mut w: impl Write, data: &[u8]) {
            let _ = w.write_all(data);
            let _ = w.flush();
        }
        let end = offset.saturating_add(data.len() as u64);
        if stream == OutputStream::Stderr {
            self.stderr = end;
            put(std::io::stderr(), data);
        } else {
            self.stdout = end;
            put(std::io::stdout(), data);
        }
    }
}

/// Runs an exec (or comes back to one) and relays it until it exits. Exits
/// the process with the exec's status.
pub async fn run(a: Access, first: exec_request::Msg, tty: bool) -> ! {
    // An attach is not answered with a start: its exec is the one named.
    let mut at = match &first {
        exec_request::Msg::Attach(at) => Position {
            exec_id: at.exec_id.clone(),
            stdout: at.stdout_offset,
            stderr: at.stderr_offset,
        },
        _ => Position {
            exec_id: String::new(),
            stdout: 0,
            stderr: 0,
        },
    };
    let mut c = connect(&a).await;
    let (tx, mut out) = client::open_exec(&mut c, &a.token, first, 16)
        .await
        .unwrap_or_else(|s| status(s));
    let raw = if tty { Raw::enter() } else { None };
    let detached = Arc::new(Notify::new());
    // Input: stdin, and for a terminal its size changes.
    tokio::spawn(relay_stdin(tx.clone(), detached.clone(), tty));
    if tty {
        tokio::spawn(relay_resizes(tx.clone()));
    }
    drop(tx);
    loop {
        let m = tokio::select! {
            m = out.message() => m,
            () = detached.notified() => {
                drop(raw);
                eprintln!(
                    "\r\ntowa: detached; come back with: towa attach {} {} --offset {} --tty",
                    a.machine, term::word(&at.exec_id), at.stdout
                );
                eprintln!("towa: {}", list_hint(&a.machine));
                std::process::exit(0);
            }
        };
        match m {
            Ok(Some(r)) => match r.msg {
                Some(exec_response::Msg::Started(s)) => {
                    at.exec_id = s.exec_id;
                    if !tty {
                        eprintln!("towa: exec {}", term::word(&at.exec_id));
                    }
                }
                Some(exec_response::Msg::Output(o)) => at.output(o.stream(), o.offset, &o.data),
                Some(exec_response::Msg::Exit(e)) => {
                    drop(raw);
                    std::process::exit(match e.status {
                        Some(exec_exit::Status::Code(c)) => c,
                        Some(exec_exit::Status::Signal(s)) => s.saturating_add(128),
                        None => 1,
                    });
                }
                None => {}
            },
            Ok(None) => {
                drop(raw);
                fail("the stream ended without an exit");
            }
            Err(s) => {
                drop(raw);
                disconnected(&a.machine, &at, tty);
                status(s);
            }
        }
    }
}

/// How to come back after the stream broke.
fn disconnected(machine: &str, at: &Position, tty: bool) {
    if at.exec_id.is_empty() {
        return;
    }
    let rest = if tty {
        " --tty".to_owned()
    } else {
        format!(" --stderr-offset {}", at.stderr)
    };
    eprintln!(
        "towa: disconnected; come back with: towa attach {machine} {} --offset {}{rest}",
        term::word(&at.exec_id),
        at.stdout
    );
    eprintln!("towa: {}", list_hint(machine));
}

fn list_hint(machine: &str) -> String {
    format!("the machine's execs and where their output ends: towa execs {machine}")
}

/// Stdin to the exec until it ends (then its stdin is closed), or for a terminal until Ctrl-]
/// (then `detached` is told).
async fn relay_stdin(tx: mpsc::Sender<ExecRequest>, detached: Arc<Notify>, tty: bool) {
    let mut stdin = tokio::io::stdin();
    let mut buf = vec![0; 16 * 1024];
    loop {
        match stdin.read(&mut buf).await {
            Ok(0) | Err(_) => {
                let m = exec_request::Msg::CloseStdin(CloseStdin {});
                tx.send(ExecRequest { msg: Some(m) }).await.ok();
                return;
            }
            Ok(n) => {
                let data = &buf[..n];
                if let Some(at) = data.iter().position(|b| tty && *b == DETACH) {
                    // What was typed before it still goes.
                    if at > 0 {
                        let m = exec_request::Msg::Stdin(data[..at].to_vec().into());
                        tx.send(ExecRequest { msg: Some(m) }).await.ok();
                    }
                    // Ending our side ends the stream; the session runs on in the machine.
                    detached.notify_one();
                    return;
                }
                let m = exec_request::Msg::Stdin(data.to_vec().into());
                if tx.send(ExecRequest { msg: Some(m) }).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The terminal's size, each time it changes.
async fn relay_resizes(tx: mpsc::Sender<ExecRequest>) {
    let Ok(mut winch) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
    else {
        return;
    };
    while winch.recv().await.is_some() {
        let t = term_size();
        let m = exec_request::Msg::Resize(Resize {
            rows: t.rows,
            cols: t.cols,
        });
        if tx.send(ExecRequest { msg: Some(m) }).await.is_err() {
            return;
        }
    }
}

pub fn start(machine: &str, argv: Vec<String>, tty: bool) -> exec_request::Msg {
    client::start(
        machine,
        client::Start {
            argv,
            tty: tty.then(term_size),
            ..Default::default()
        },
    )
}

pub fn attach(
    machine: &str,
    exec_id: &str,
    offset: u64,
    stderr_offset: u64,
    tty: bool,
) -> exec_request::Msg {
    client::attach(machine, exec_id, offset, stderr_offset, tty.then(term_size))
}

pub fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

pub async fn get(a: Access, path: String) {
    let mut c = connect(&a).await;
    let mut s = client::read_file(&mut c, &a.token, &a.machine, &path, 0, 0)
        .await
        .unwrap_or_else(|s| status(s));
    let mut out = std::io::stdout();
    while let Some(chunk) = s.message().await.unwrap_or_else(|s| status(s)) {
        out.write_all(&chunk.data).unwrap_or_else(|e| fail(e));
    }
}

/// Stdin as it is sent: a file redirected in is read as it goes, its size known; a pipe is
/// read whole first (the size goes first), then sent in pieces.
async fn stdin_content() -> (
    u64,
    std::pin::Pin<Box<dyn tokio_stream::Stream<Item = std::io::Result<Vec<u8>>> + Send>>,
) {
    let fd = match std::io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => fd,
        // Stdin closed (`<&-`): nothing, as std's stdin reads it.
        Err(e) if e.raw_os_error() == Some(libc::EBADF) => {
            return (0, Box::pin(client::chunks(vec![])));
        }
        Err(e) => fail(e),
    };
    let mut f = std::fs::File::from(fd);
    // Only a file on disk: /proc and /sys say "a regular file" of 0 or 4096 bytes whatever
    // they hold, and have no blocks; those (and any file with no blocks) are read whole.
    if let Ok(m) = f.metadata()
        && m.is_file()
        && m.len() > 0
        && std::os::unix::fs::MetadataExt::blocks(&m) > 0
    {
        use std::io::Seek;
        let at = f.stream_position().unwrap_or(0);
        let size = m.len().saturating_sub(at);
        let f = tokio::fs::File::from_std(f);
        return (size, Box::pin(client::read_chunks(f, size)));
    }
    let mut content = vec![];
    tokio::io::stdin()
        .read_to_end(&mut content)
        .await
        .unwrap_or_else(|e| fail(e));
    (content.len() as u64, Box::pin(client::chunks(content)))
}

/// Writes stdin to `path` in the machine.
pub async fn put(a: Access, path: String, mode: u32, user: String) -> u64 {
    let (size, content) = stdin_content().await;
    let mut c = connect(&a).await;
    let h = Header { path, mode, user };
    match client::write_file(&mut c, &a.token, &a.machine, h, size, content).await {
        Ok(n) => n,
        Err(WriteError::Read(e)) => fail(format!("standard input: {e}")),
        Err(WriteError::Status(s)) => status(s),
    }
}

pub async fn stat(a: Access, path: String) -> serde_json::Value {
    let mut c = connect(&a).await;
    let req = StatFileRequest {
        machine_id: a.machine.clone(),
        path,
    };
    let req = client::authorized(&a.token, req).unwrap_or_else(|s| status(s));
    let i = c
        .stat_file(req)
        .await
        .unwrap_or_else(|s| status(s))
        .into_inner();
    serde_json::json!({
        "size": i.size,
        "kind": format!("{:?}", i.kind()).to_lowercase(),
        "mode": format!("{:o}", i.mode),
        "uid": i.uid,
        "gid": i.gid,
        "mtime_ms": i.mtime_ms,
    })
}

/// The machine's execs, the newest first; with `running`, only those still running.
pub async fn list(a: Access, running: bool) -> serde_json::Value {
    let mut c = connect(&a).await;
    let execs = match client::list_execs(&mut c, &a.token, &a.machine).await {
        Ok(execs) => execs,
        Err(s) if s.code() == tonic::Code::Unimplemented => {
            fail("the machine's node cannot list execs (a towa-node older than ListExecs)")
        }
        Err(s) => status(s),
    };
    let execs: Vec<_> = execs
        .into_iter()
        .filter(|i| !running || i.state() == ExecState::Running)
        .map(Listed::from)
        .collect();
    serde_json::json!({ "execs": execs })
}
