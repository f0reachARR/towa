//! Exec: processes that outlive the connection that started them.
//!
//! Each exec has an id and a bounded buffer per output stream. Positions in
//! a stream count every byte the process ever wrote to it, so a reader that
//! comes back with the position it reached reads on from there. When that
//! position has already left the buffer, the reader gets the oldest bytes
//! still there and sees the gap in the offset.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::unix::AsyncFd;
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
    /// Finished execs are kept for late readers until their output adds up
    /// to this; older ones are forgotten first. The newest is always kept.
    pub keep_finished_bytes: usize,
    /// And no more than this many.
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
            keep_finished_bytes: 16 * 1024 * 1024,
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
    /// A PTY session: the process gets a new terminal of this size as its
    /// controlling terminal; its output is one stream (stdout).
    pub tty: Option<TtySize>,
    /// `TERM` for a PTY session.
    pub term: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtySize {
    pub rows: u16,
    pub cols: u16,
}

/// A PTY's master side, nonblocking, for tokio.
struct Pty {
    master: AsyncFd<OwnedFd>,
    size: Mutex<TtySize>,
}

impl Pty {
    fn open(size: TtySize) -> Result<(Pty, OwnedFd), ErrorDetail> {
        let failed = |what: &str| {
            error(
                ErrorKind::SpawnFailed,
                format!("{what}: {}", std::io::Error::last_os_error()),
            )
        };
        // Both ends close-on-exec from the start (openpty's are not, and a
        // spawn on another thread in between would inherit them).
        // SAFETY: posix_openpt returns a new descriptor or -1.
        let m = unsafe {
            libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
        };
        if m < 0 {
            return Err(failed("posix_openpt"));
        }
        // SAFETY: m is a new descriptor we own.
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: grantpt and unlockpt take the master; ptsname_r fills a
        // buffer of the length given.
        unsafe {
            if libc::grantpt(m) != 0 || libc::unlockpt(m) != 0 {
                return Err(failed("unlockpt"));
            }
            if libc::ptsname_r(m, name.as_mut_ptr(), name.len()) != 0 {
                return Err(failed("ptsname"));
            }
        }
        // SAFETY: name is NUL-terminated by ptsname_r.
        let s = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if s < 0 {
            return Err(failed("the PTY's terminal"));
        }
        // SAFETY: s is a new descriptor we own.
        let slave = unsafe { OwnedFd::from_raw_fd(s) };
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads a winsize.
        unsafe { libc::ioctl(m, libc::TIOCSWINSZ, &ws) };
        // SAFETY: the descriptor is owned by the AsyncFd from here on and
        // never duplicated or closed elsewhere while registered.
        let master = unsafe { AsyncFd::register(master) }
            .map_err(|e| error(ErrorKind::SpawnFailed, format!("the PTY: {e}")))?;
        Ok((
            Pty {
                master,
                size: Mutex::new(size),
            },
            slave,
        ))
    }

    /// Sets the terminal's size; the foreground process gets SIGWINCH.
    fn resize(&self, size: TtySize) {
        let mut current = self.size.lock().unwrap();
        self.set_size(size, &mut current);
    }

    /// Under the size's lock, so a redraw and a client's resize do not
    /// interleave.
    fn set_size(&self, size: TtySize, current: &mut TtySize) {
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads a winsize.
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        *current = size;
    }

    async fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let mut ready = self.master.readable().await?;
            match ready.try_io(|fd| {
                // SAFETY: reading into a buffer we own.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(r) => return r,
                Err(_would_block) => continue,
            }
        }
    }

    async fn write_all(&self, mut data: &[u8]) -> std::io::Result<()> {
        while !data.is_empty() {
            let mut ready = self.master.writable().await?;
            match ready.try_io(|fd| {
                // SAFETY: writing from a slice we hold.
                let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(n)) => data = &data[n..],
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }

    /// The terminal's end-of-file character (Ctrl-D unless changed).
    fn veof(&self) -> u8 {
        // SAFETY: tcgetattr fills a termios we own.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(self.master.as_raw_fd(), &mut t) == 0 {
                t.c_cc[libc::VEOF]
            } else {
                4
            }
        }
    }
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
    /// Added to every exec's environment (Configure: placeholders and the like); the exec's own
    /// variables win.
    extra_env: Mutex<HashMap<String, String>>,
}

#[derive(Default)]
struct Table {
    execs: HashMap<String, Arc<Exec>>,
    /// Finished execs, oldest first, with the bytes they keep.
    finished: VecDeque<(String, usize)>,
    finished_bytes: usize,
}

impl Execs {
    pub fn new(config: Config) -> Self {
        Execs {
            shared: Arc::new(Shared {
                config,
                table: Mutex::default(),
                extra_env: Mutex::default(),
            }),
        }
    }

    /// Replaces the variables added to every later exec.
    pub fn set_extra_env(&self, env: HashMap<String, String>) {
        *self.shared.extra_env.lock().unwrap() = env;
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

        // A user's home may not exist (nobody's is /nonexistent): start in /.
        let cwd = if !spec.cwd.is_empty() {
            spec.cwd.clone()
        } else if std::path::Path::new(&home).is_dir() {
            home.clone()
        } else {
            "/".into()
        };
        if !std::path::Path::new(&cwd).is_dir() {
            return Err(error(ErrorKind::SpawnFailed, format!("no directory {cwd}")));
        }
        let mut cmd = Command::new(program);
        cmd.args(&spec.argv[1..])
            .env_clear()
            .env("PATH", DEFAULT_PATH)
            .env("HOME", &home)
            .current_dir(&cwd);
        let pty = match spec.tty {
            None => {
                cmd.stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    // Its own group, so a signal reaches what it started too.
                    .process_group(0);
                None
            }
            Some(size) => {
                let (pty, slave) = Pty::open(size)?;
                let dup = |fd: &OwnedFd| {
                    fd.try_clone()
                        .map_err(|e| error(ErrorKind::SpawnFailed, format!("the PTY: {e}")))
                };
                cmd.stdin(Stdio::from(dup(&slave)?))
                    .stdout(Stdio::from(dup(&slave)?))
                    .stderr(Stdio::from(slave))
                    .env(
                        "TERM",
                        if spec.term.is_empty() {
                            "xterm-256color"
                        } else {
                            &spec.term
                        },
                    );
                // A session of its own (so also its own group), with the
                // terminal as its controlling terminal.
                // SAFETY: only async-signal-safe calls between fork and exec.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                Some(Arc::new(pty))
            }
        };
        if let Some(u) = &user {
            cmd.uid(u.uid)
                .gid(u.gid)
                .env("USER", &u.name)
                .env("LOGNAME", &u.name);
        }
        cmd.envs(self.shared.extra_env.lock().unwrap().iter());
        cmd.envs(&spec.env);

        let mut child = cmd.spawn().map_err(|e| {
            error(
                ErrorKind::SpawnFailed,
                format!("cannot start {program}: {e}"),
            )
        })?;
        // The slave's copies in this process close with the command, so the
        // master reads EIO once the session's processes are gone.
        drop(cmd);
        let pid = child.id().expect("a child that was just spawned has a pid") as i32;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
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
            pty: pty.clone(),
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
            let (out, err) = match (pty, stdout, stderr) {
                (Some(p), _, _) => (tokio::spawn(pump_pty(e.clone(), p)), tokio::spawn(async {})),
                (None, Some(o), Some(r)) => (
                    tokio::spawn(pump(e.clone(), Stream::Stdout, o)),
                    tokio::spawn(pump(e.clone(), Stream::Stderr, r)),
                ),
                _ => unreachable!("pipes or a PTY"),
            };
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
            let kept = {
                let mut st = e.state.lock().unwrap();
                st.exit = Some(exit);
                st.out.iter_mut().map(Ring::shrink).sum::<usize>()
            };
            // The table first, so a reader that sees the exit sees the
            // table as it will stay.
            let mut table = shared.table.lock().unwrap();
            table.finished.push_back((e.id.clone(), kept));
            table.finished_bytes += kept;
            while table.finished.len() > 1
                && (table.finished.len() > shared.config.keep_finished
                    || table.finished_bytes > shared.config.keep_finished_bytes)
            {
                let (old, bytes) = table.finished.pop_front().expect("more than one");
                table.finished_bytes -= bytes;
                table.execs.remove(&old);
            }
            drop(table);
            e.changed.send_replace(());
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

/// A PTY's output, into stdout. EIO (every slave closed) is the end.
async fn pump_pty(exec: Arc<Exec>, pty: Arc<Pty>) {
    let mut buf = vec![0; CHUNK];
    loop {
        match pty.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                exec.state.lock().unwrap().out[Stream::Stdout as usize].push(&buf[..n]);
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
    /// A PTY session's terminal.
    pty: Option<Arc<Pty>>,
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
        if let Some(p) = &self.pty {
            let _ = p.write_all(data).await;
            return;
        }
        let mut stdin = self.stdin.lock().await;
        if let Some(pipe) = stdin.as_mut()
            && pipe.write_all(data).await.is_err()
        {
            stdin.take();
        }
    }

    /// Closes stdin; for a PTY session, sends the terminal's end of file.
    pub async fn close_stdin(&self) {
        if let Some(p) = &self.pty {
            let _ = p.write_all(&[p.veof()]).await;
            return;
        }
        self.stdin.lock().await.take();
    }

    pub fn is_tty(&self) -> bool {
        self.pty.is_some()
    }

    /// A PTY session's new size. Ignored for an exec without one.
    pub fn resize(&self, size: TtySize) {
        if let Some(p) = &self.pty {
            p.resize(size);
        }
    }

    /// For a client that comes back to a PTY session: its size, and a
    /// redraw. Full-screen programs draw again on SIGWINCH, but only if the
    /// size they read differs from what they had, and two quick changes may
    /// arrive as one: so the size changes, a moment passes, and it changes
    /// to the client's.
    pub async fn redraw(&self, size: TtySize) {
        let Some(p) = &self.pty else { return };
        let other = TtySize {
            rows: size.rows,
            cols: if size.cols > 1 {
                size.cols - 1
            } else {
                size.cols + 1
            },
        };
        p.resize(other);
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Unless a client set a size meanwhile: the last one sent wins.
        let mut current = p.size.lock().unwrap();
        if *current == other {
            p.set_size(size, &mut current);
        }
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

    /// Gives back unused room; returns the bytes kept.
    fn shrink(&mut self) -> usize {
        self.buf.shrink_to_fit();
        self.buf.len()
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

pub(crate) struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

fn lookup_group(group: &std::path::Path, name: &str) -> Result<u32, ErrorDetail> {
    let text = std::fs::read_to_string(group).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.len() >= 3 && f[0] == name).then(|| f[2].parse().ok())?
        })
        .next()
        .ok_or_else(|| error(ErrorKind::SpawnFailed, format!("no group {name}")))
}

/// A user as images name them: `name`, `uid`, `name:group` or `uid:gid`.
/// A numeric uid need not be in passwd; a name must, and so must a group
/// name in `group` beside it.
pub(crate) fn lookup_user(passwd: &std::path::Path, spec: &str) -> Result<User, ErrorDetail> {
    let (who, group) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let gid_override = match group {
        None => None,
        Some(g) => Some(match g.parse::<u32>() {
            Ok(gid) => gid,
            Err(_) => lookup_group(&passwd.with_file_name("group"), g)?,
        }),
    };
    let text = std::fs::read_to_string(passwd).unwrap_or_default();
    let numeric = who.parse::<u32>().ok();
    for line in text.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 {
            continue;
        }
        let (Ok(uid), Ok(gid)) = (f[2].parse::<u32>(), f[3].parse::<u32>()) else {
            continue;
        };
        if f[0] == who || numeric == Some(uid) {
            return Ok(User {
                name: f[0].into(),
                uid,
                gid: gid_override.unwrap_or(gid),
                home: f[5].into(),
            });
        }
    }
    match numeric {
        Some(uid) => Ok(User {
            name: uid.to_string(),
            uid,
            gid: gid_override.unwrap_or(uid),
            home: "/".into(),
        }),
        None => Err(error(ErrorKind::SpawnFailed, format!("no user {who}"))),
    }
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

    async fn run_to_exit(execs: &Execs, argv: &[&str]) -> Arc<Exec> {
        let e = execs
            .start(Spec {
                argv: argv.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            })
            .unwrap();
        let mut r = e.reader(0, 0).unwrap();
        while let Some(ev) = r.next().await {
            if matches!(ev, Event::Exit(_)) {
                break;
            }
        }
        e
    }

    #[tokio::test]
    async fn finished_execs_are_forgotten_by_bytes_but_the_newest_stays() {
        let execs = Execs::new(Config {
            keep_finished_bytes: 10,
            ..Default::default()
        });
        let a = run_to_exit(&execs, &["printf", "12345678"]).await;
        let b = run_to_exit(&execs, &["printf", "12345678"]).await;
        assert!(execs.get(a.id()).is_none(), "the older one is forgotten");
        assert!(execs.get(b.id()).is_some());
        // Over the limit alone, the newest is still kept.
        let c = run_to_exit(&execs, &["printf", "0123456789abcdef"]).await;
        assert!(execs.get(b.id()).is_none());
        assert!(execs.get(c.id()).is_some());
    }

    #[tokio::test]
    async fn a_pty_session_echoes_and_reports_its_terminal() {
        let execs = Execs::new(Config::default());
        let e = execs
            .start(Spec {
                argv: vec!["sh".into()],
                tty: Some(TtySize { rows: 24, cols: 80 }),
                ..Default::default()
            })
            .unwrap();
        e.write_stdin(b"stty size; exit 3\n").await;
        let mut r = e.reader(0, 0).unwrap();
        let mut out = vec![];
        let exit = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match r.next().await {
                    Some(Event::Output { data, stream, .. }) => {
                        assert_eq!(stream, Stream::Stdout);
                        out.extend(data);
                    }
                    Some(Event::Exit(x)) => return x,
                    None => panic!("no exit"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out; read {:?}", String::from_utf8_lossy(&out)));
        assert_eq!(exit, Exit::Code(3));
        assert!(
            String::from_utf8_lossy(&out).contains("24 80"),
            "{:?}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn users_come_from_passwd() {
        let etc = std::env::temp_dir().join(format!("towa-etc-{}", std::process::id()));
        std::fs::create_dir_all(&etc).unwrap();
        let dir = etc.join("passwd");
        std::fs::write(
            &dir,
            "root:x:0:0:root:/root:/bin/sh\nagent:x:1000:1001::/home/agent:/bin/sh\n",
        )
        .unwrap();
        let u = lookup_user(&dir, "agent").unwrap();
        assert_eq!((u.uid, u.gid, u.home.as_str()), (1000, 1001, "/home/agent"));
        let u = lookup_user(&dir, "1000:5").unwrap();
        assert_eq!((u.name.as_str(), u.uid, u.gid), ("agent", 1000, 5));
        let u = lookup_user(&dir, "4242").unwrap();
        assert_eq!((u.uid, u.gid, u.home.as_str()), (4242, 4242, "/"));
        assert!(lookup_user(&dir, "agent:nosuch").is_err());
        std::fs::write(dir.with_file_name("group"), "root:x:0:\nstaff:x:50:agent\n").unwrap();
        assert_eq!(lookup_user(&dir, "agent:staff").unwrap().gid, 50);
        let e = lookup_user(&dir, "nobody").err().unwrap();
        assert_eq!(e.kind(), ErrorKind::SpawnFailed);
        std::fs::remove_dir_all(etc).unwrap();
    }
}
