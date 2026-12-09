//! Into a machine: the CLI gets a token from towa-api, then talks to the
//! node's data plane directly (docs/design/machine-ops.md).

use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use towa_node_proto::v1::data_client::DataClient;
use towa_node_proto::v1::{
    CloseStdin, ErrorDetail, ExecAttach, ExecRequest, ExecStart, OutputStream, ReadFileRequest,
    Resize, StatFileRequest, Tty, WriteFileHeader, WriteFileRequest, exec_exit, exec_request,
    exec_response, write_file_request,
};

/// What `POST /v1/machines/{id}/connect` answered.
pub struct Access {
    pub machine: String,
    pub endpoint: String,
    pub token: String,
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("towa: {e}");
    std::process::exit(1);
}

fn status(s: tonic::Status) -> ! {
    match ErrorDetail::from_status(&s) {
        Some(d) => fail(format!("{:?}: {}", d.kind(), d.message)),
        None => fail(s.message()),
    }
}

async fn client(a: &Access) -> DataClient<Channel> {
    DataClient::connect(a.endpoint.clone())
        .await
        .unwrap_or_else(|e| fail(format!("{}: {e}", a.endpoint)))
}

fn authorized<T>(a: &Access, msg: T) -> tonic::Request<T> {
    let mut req = tonic::Request::new(msg);
    req.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", a.token).parse().expect("ASCII"),
    );
    req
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

/// Runs an exec (or comes back to one) and relays it until it exits. Exits
/// the process with the exec's status.
pub async fn run(a: Access, first: exec_request::Msg, tty: bool) -> ! {
    // An attach is not answered with a start: its exec is the one named.
    let (mut exec_id, mut offset, mut err_offset) = match &first {
        exec_request::Msg::Attach(at) => (at.exec_id.clone(), at.stdout_offset, at.stderr_offset),
        _ => (String::new(), 0, 0),
    };
    let mut c = client(&a).await;
    let (tx, rx) = mpsc::channel(16);
    tx.send(ExecRequest { msg: Some(first) }).await.ok();
    let mut out = c
        .exec(authorized(&a, ReceiverStream::new(rx)))
        .await
        .unwrap_or_else(|s| status(s))
        .into_inner();
    let raw = if tty { Raw::enter() } else { None };
    let detached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Input: stdin, and for a terminal its size changes.
    {
        let tx = tx.clone();
        let detached = detached.clone();
        tokio::spawn(async move {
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
                                let m = exec_request::Msg::Stdin(data[..at].to_vec());
                                tx.send(ExecRequest { msg: Some(m) }).await.ok();
                            }
                            detached.store(true, std::sync::atomic::Ordering::SeqCst);
                            // Ending our side ends the stream; the session
                            // runs on in the machine.
                            return;
                        }
                        let m = exec_request::Msg::Stdin(data.to_vec());
                        if tx.send(ExecRequest { msg: Some(m) }).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
    }
    if tty {
        let tx = tx.clone();
        tokio::spawn(async move {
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
        });
    }
    drop(tx);
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    loop {
        if detached.load(std::sync::atomic::Ordering::SeqCst) {
            drop(raw);
            eprintln!(
                "\r\ntowa: detached; come back with: towa attach {} {exec_id} --offset {offset} --tty",
                a.machine
            );
            std::process::exit(0);
        }
        let m = tokio::select! {
            m = out.message() => m,
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => continue,
        };
        match m {
            Ok(Some(r)) => match r.msg {
                Some(exec_response::Msg::Started(s)) => {
                    exec_id = s.exec_id;
                    if !tty {
                        eprintln!("towa: exec {exec_id}");
                    }
                }
                Some(exec_response::Msg::Output(o)) => {
                    let w: &mut dyn Write = if o.stream() == OutputStream::Stderr {
                        err_offset = o.offset + o.data.len() as u64;
                        &mut stderr
                    } else {
                        offset = o.offset + o.data.len() as u64;
                        &mut stdout
                    };
                    let _ = w.write_all(&o.data);
                    let _ = w.flush();
                }
                Some(exec_response::Msg::Exit(e)) => {
                    drop(raw);
                    std::process::exit(match e.status {
                        Some(exec_exit::Status::Code(c)) => c,
                        Some(exec_exit::Status::Signal(s)) => 128 + s,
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
                if !exec_id.is_empty() {
                    let rest = if tty {
                        " --tty".to_owned()
                    } else {
                        format!(" --stderr-offset {err_offset}")
                    };
                    eprintln!(
                        "towa: disconnected; come back with: towa attach {} {exec_id} --offset {offset}{rest}",
                        a.machine
                    );
                }
                status(s);
            }
        }
    }
}

pub fn start(machine: &str, argv: Vec<String>, tty: bool) -> exec_request::Msg {
    exec_request::Msg::Start(ExecStart {
        machine_id: machine.into(),
        argv,
        tty: tty.then(term_size),
        ..Default::default()
    })
}

pub fn attach(
    machine: &str,
    exec_id: &str,
    offset: u64,
    stderr_offset: u64,
    tty: bool,
) -> exec_request::Msg {
    exec_request::Msg::Attach(ExecAttach {
        machine_id: machine.into(),
        exec_id: exec_id.into(),
        stdout_offset: offset,
        stderr_offset,
        tty: tty.then(term_size),
    })
}

pub fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

pub async fn get(a: Access, path: String) {
    let mut c = client(&a).await;
    let req = ReadFileRequest {
        machine_id: a.machine.clone(),
        path,
        offset: 0,
        length: 0,
    };
    let mut s = c
        .read_file(authorized(&a, req))
        .await
        .unwrap_or_else(|s| status(s))
        .into_inner();
    let mut out = std::io::stdout();
    while let Some(chunk) = s.message().await.unwrap_or_else(|s| status(s)) {
        out.write_all(&chunk.data).unwrap_or_else(|e| fail(e));
    }
}

/// Writes stdin to `path` in the machine (whole: read first, then sent).
pub async fn put(a: Access, path: String, mode: u32, user: String) -> u64 {
    let mut content = vec![];
    std::io::stdin()
        .read_to_end(&mut content)
        .unwrap_or_else(|e| fail(e));
    let mut msgs = vec![WriteFileRequest {
        msg: Some(write_file_request::Msg::Header(WriteFileHeader {
            machine_id: a.machine.clone(),
            path,
            mode,
            user,
            size: content.len() as u64,
        })),
    }];
    msgs.extend(content.chunks(64 * 1024).map(|c| WriteFileRequest {
        msg: Some(write_file_request::Msg::Data(c.to_vec())),
    }));
    let mut c = client(&a).await;
    c.write_file(authorized(&a, tokio_stream::iter(msgs)))
        .await
        .unwrap_or_else(|s| status(s))
        .into_inner()
        .size
}

pub async fn stat(a: Access, path: String) -> serde_json::Value {
    let mut c = client(&a).await;
    let req = StatFileRequest {
        machine_id: a.machine.clone(),
        path,
    };
    let i = c
        .stat_file(authorized(&a, req))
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
