//! Exec: processes that outlive the connection that started them.
//!
//! Each exec has an id and a bounded buffer per output stream. Positions in
//! a stream count every byte the process ever wrote to it, so a reader that
//! comes back with the position it reached reads on from there. When that
//! position has already left the buffer, the reader gets the oldest bytes
//! still there and sees the gap in the offset.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::watch;
use towa_guest_proto::v1::{ErrorDetail, ErrorKind};

const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The most bytes in one output chunk.
pub const CHUNK: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct Config {
    /// Bytes kept per output stream of each exec.
    pub buffer_bytes: usize,
    /// Finished execs kept for late readers; older ones are forgotten.
    pub keep_finished: usize,
    /// How long to wait for the output pipes to close once the process has
    /// exited. Something it left in the background may hold them open.
    pub pipe_grace: Duration,
    pub passwd: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            buffer_bytes: 1024 * 1024,
            keep_finished: 256,
            pipe_grace: Duration::from_secs(1),
            passwd: "/etc/passwd".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout = 0,
    Stderr = 1,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Output {
        stream: Stream,
        offset: u64,
        data: Vec<u8>,
    },
    /// The last event: both streams are drained.
    Exit(Exit),
}

#[derive(Clone, Debug, Default)]
pub struct Spec {
    pub argv: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: String,
    pub user: String,
}

fn error(kind: ErrorKind, message: impl Into<String>) -> ErrorDetail {
    ErrorDetail::new(kind, message)
}

/// The execs of one machine.
#[derive(Clone)]
pub struct Execs {
    shared: Arc<Shared>,
}

struct Shared {
    config: Config,
    table: Mutex<Table>,
}

#[derive(Default)]
struct Table {
    execs: HashMap<String, Arc<Exec>>,
    finished: VecDeque<String>,
}

impl Execs {
    pub fn new(config: Config) -> Self {
        Execs {
            shared: Arc::new(Shared {
                config,
                table: Mutex::default(),
            }),
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<Exec>> {
        self.shared.table.lock().unwrap().execs.get(id).cloned()
    }

    pub fn start(&self, spec: Spec) -> Result<Arc<Exec>, ErrorDetail> {
        let Some(program) = spec.argv.first() else {
            return Err(error(ErrorKind::InvalidArgument, "argv is empty"));
        };
        let user = if spec.user.is_empty() {
            None
        } else {
            Some(lookup_user(&self.shared.config.passwd, &spec.user)?)
        };
        let home = match &user {
            Some(u) => u.home.clone(),
            None => std::env::var("HOME").unwrap_or_else(|_| "/".into()),
        };

        let mut cmd = Command::new(program);
        cmd.args(&spec.argv[1..])
            .env_clear()
            .env("PATH", DEFAULT_PATH)
            .env("HOME", &home)
            .current_dir(if spec.cwd.is_empty() {
                &home
            } else {
                &spec.cwd
            })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, so a signal reaches what it started too.
            .process_group(0);
        if let Some(u) = &user {
            cmd.uid(u.uid)
                .gid(u.gid)
                .env("USER", &u.name)
                .env("LOGNAME", &u.name);
        }
        cmd.envs(&spec.env);

        let mut child = cmd.spawn().map_err(|e| {
            error(
                ErrorKind::SpawnFailed,
                format!("cannot start {program}: {e}"),
            )
        })?;
        let pid = child.id().expect("a child that was just spawned has a pid") as i32;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let cap = self.shared.config.buffer_bytes;
        let (changed, _) = watch::channel(());
        let exec = Arc::new(Exec {
            id: uuid::Uuid::new_v4().to_string(),
            pid,
            state: Mutex::new(State {
                out: [Ring::new(cap), Ring::new(cap)],
                exit: None,
            }),
            changed,
            stdin: tokio::sync::Mutex::new(child.stdin.take()),
        });
        self.shared
            .table
            .lock()
            .unwrap()
            .execs
            .insert(exec.id.clone(), exec.clone());

        let shared = self.shared.clone();
        let e = exec.clone();
        tokio::spawn(async move {
            let out = tokio::spawn(pump(e.clone(), Stream::Stdout, stdout));
            let err = tokio::spawn(pump(e.clone(), Stream::Stderr, stderr));
            let (out_abort, err_abort) = (out.abort_handle(), err.abort_handle());
            let exit = match child.wait().await {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt;
                    match (status.code(), status.signal()) {
                        (Some(c), _) => Exit::Code(c),
                        (None, Some(s)) => Exit::Signal(s),
                        (None, None) => Exit::Code(-1),
                    }
                }
                Err(err) => {
                    tracing::error!(exec = %e.id, %err, "waiting for an exec failed");
                    Exit::Code(-1)
                }
            };
            let drained = async {
                let _ = out.await;
                let _ = err.await;
            };
            if tokio::time::timeout(shared.config.pipe_grace, drained)
                .await
                .is_err()
            {
                out_abort.abort();
                err_abort.abort();
            }
            e.stdin.lock().await.take();
            e.state.lock().unwrap().exit = Some(exit);
            e.changed.send_replace(());

            let mut table = shared.table.lock().unwrap();
            table.finished.push_back(e.id.clone());
            while table.finished.len() > shared.config.keep_finished {
                if let Some(old) = table.finished.pop_front() {
                    table.execs.remove(&old);
                }
            }
        });
        Ok(exec)
    }

    /// Kills every exec still running, with what it started. For a machine
    /// that stops: nothing in it survives.
    pub fn kill_all(&self) {
        let table = self.shared.table.lock().unwrap();
        for e in table.execs.values() {
            if e.state.lock().unwrap().exit.is_none() {
                e.kill_group(libc::SIGKILL);
            }
        }
    }
}

async fn pump(exec: Arc<Exec>, stream: Stream, mut pipe: impl AsyncRead + Unpin) {
    let mut buf = vec![0; CHUNK];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                exec.state.lock().unwrap().out[stream as usize].push(&buf[..n]);
                exec.changed.send_replace(());
            }
        }
    }
}

pub struct Exec {
    id: String,
    /// Also the process group.
    pid: i32,
    state: Mutex<State>,
    changed: watch::Sender<()>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
}

struct State {
    out: [Ring; 2],
    /// Set once the process has exited and its output is in the buffers.
    exit: Option<Exit>,
}

impl Exec {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Reads from the given positions on. A position past what the stream
    /// has written so far is a mistake of the caller.
    pub fn reader(self: &Arc<Self>, stdout: u64, stderr: u64) -> Result<Reader, ErrorDetail> {
        let st = self.state.lock().unwrap();
        for (name, pos, ring) in [
            ("stdout", stdout, &st.out[0]),
            ("stderr", stderr, &st.out[1]),
        ] {
            if pos > ring.end() {
                return Err(error(
                    ErrorKind::InvalidArgument,
                    format!("{name} offset {pos} is past its end {}", ring.end()),
                ));
            }
        }
        Ok(Reader {
            exec: self.clone(),
            pos: [stdout, stderr],
            rx: self.changed.subscribe(),
            next_stream: 0,
            done: false,
        })
    }

    /// Writes to the process's stdin. Ignored once stdin is closed or the
    /// process stopped reading.
    pub async fn write_stdin(&self, data: &[u8]) {
        let mut stdin = self.stdin.lock().await;
        if let Some(pipe) = stdin.as_mut()
            && pipe.write_all(data).await.is_err()
        {
            stdin.take();
        }
    }

    pub async fn close_stdin(&self) {
        self.stdin.lock().await.take();
    }

    /// Sends `signal` to the process and what it started.
    pub fn signal(&self, signal: i32) -> Result<(), ErrorDetail> {
        if self.state.lock().unwrap().exit.is_some() {
            return Ok(());
        }
        if self.kill_group(signal) {
            Ok(())
        } else {
            Err(error(
                ErrorKind::InvalidArgument,
                format!("cannot send signal {signal}"),
            ))
        }
    }

    /// False only for a signal the kernel refuses.
    fn kill_group(&self, signal: i32) -> bool {
        // SAFETY: kill takes no pointers; a negative pid names the group.
        let r = unsafe { libc::kill(-self.pid, signal) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

pub struct Reader {
    exec: Arc<Exec>,
    pos: [u64; 2],
    rx: watch::Receiver<()>,
    /// Which stream to look at first, so neither starves the other.
    next_stream: usize,
    done: bool,
}

impl Reader {
    /// The next output, then the exit, then `None`.
    pub async fn next(&mut self) -> Option<Event> {
        if self.done {
            return None;
        }
        loop {
            self.rx.borrow_and_update();
            {
                let st = self.exec.state.lock().unwrap();
                for i in 0..2 {
                    let s = (self.next_stream + i) % 2;
                    if let Some((offset, data)) = st.out[s].read(self.pos[s], CHUNK) {
                        self.pos[s] = offset + data.len() as u64;
                        self.next_stream = (s + 1) % 2;
                        let stream = if s == 0 {
                            Stream::Stdout
                        } else {
                            Stream::Stderr
                        };
                        return Some(Event::Output {
                            stream,
                            offset,
                            data,
                        });
                    }
                }
                if let Some(exit) = st.exit {
                    self.done = true;
                    return Some(Event::Exit(exit));
                }
            }
            if self.rx.changed().await.is_err() {
                return None;
            }
        }
    }
}

/// The last `cap` bytes of a stream, and where they start in it.
struct Ring {
    buf: VecDeque<u8>,
    start: u64,
    cap: usize,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Ring {
            buf: VecDeque::new(),
            start: 0,
            cap,
        }
    }

    fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    fn push(&mut self, data: &[u8]) {
        self.buf.extend(data);
        if self.buf.len() > self.cap {
            let excess = self.buf.len() - self.cap;
            self.buf.drain(..excess);
            self.start += excess as u64;
        }
    }

    /// Up to `max` bytes from `from`, or from the oldest byte kept if `from`
    /// has left the buffer.
    fn read(&self, from: u64, max: usize) -> Option<(u64, Vec<u8>)> {
        let from = from.max(self.start);
        if from >= self.end() {
            return None;
        }
        let i = (from - self.start) as usize;
        let n = max.min(self.buf.len() - i);
        Some((from, self.buf.range(i..i + n).copied().collect()))
    }
}

struct User {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
}

fn lookup_user(passwd: &std::path::Path, name: &str) -> Result<User, ErrorDetail> {
    let text = std::fs::read_to_string(passwd).map_err(|e| {
        error(
            ErrorKind::SpawnFailed,
            format!("cannot read {}: {e}", passwd.display()),
        )
    })?;
    for line in text.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 7
            && f[0] == name
            && let (Ok(uid), Ok(gid)) = (f[2].parse(), f[3].parse())
        {
            return Ok(User {
                name: name.into(),
                uid,
                gid,
                home: f[5].into(),
            });
        }
    }
    Err(error(ErrorKind::SpawnFailed, format!("no user {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_last_bytes_and_their_position() {
        let mut r = Ring::new(4);
        r.push(b"abc");
        assert_eq!(r.read(0, 10), Some((0, b"abc".to_vec())));
        r.push(b"def");
        assert_eq!(r.end(), 6);
        // 0 and 1 are gone: read from the oldest kept.
        assert_eq!(r.read(0, 10), Some((2, b"cdef".to_vec())));
        assert_eq!(r.read(5, 10), Some((5, b"f".to_vec())));
        assert_eq!(r.read(6, 10), None);
        assert_eq!(r.read(2, 2), Some((2, b"cd".to_vec())));
    }

    #[test]
    fn users_come_from_passwd() {
        let dir = std::env::temp_dir().join(format!("towa-passwd-{}", std::process::id()));
        std::fs::write(
            &dir,
            "root:x:0:0:root:/root:/bin/sh\nagent:x:1000:1001::/home/agent:/bin/sh\n",
        )
        .unwrap();
        let u = lookup_user(&dir, "agent").unwrap();
        assert_eq!((u.uid, u.gid, u.home.as_str()), (1000, 1001, "/home/agent"));
        let e = lookup_user(&dir, "nobody").err().unwrap();
        assert_eq!(e.kind(), ErrorKind::SpawnFailed);
        std::fs::remove_file(dir).unwrap();
    }
}
