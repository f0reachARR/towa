//! The Firecracker runtime on a real host: dm-thin, jailer, vsock, the
//! guest agent in the initramfs. Needs root and KVM; runs only when
//! TOWA_FC_TEST=1, with:
//!
//! - TOWA_FC_BIN: a directory with `firecracker` and `jailer`
//! - TOWA_FC_KERNEL: the guest kernel (images/guest/kernel/build.sh)
//! - TOWA_FC_INITRAMFS: images/guest/initramfs/build.sh's output
//! - TOWA_FC_IMAGE: an ext4 image (a `docker export` of ubuntu:24.04)
//!
//! and for the gVisor runtime as well (its tests are skipped without):
//!
//! - TOWA_GV_RUNSC: runsc
//! - TOWA_GV_AGENT: a static towa-guest-agent
//!
//! Each run makes its own small thin pool on loop devices and its own
//! names (prefix `twt<pid>`), and removes all of it at the end, also when
//! a check fails.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)] // a test reads as one scenario

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::exec::*;
use common::exec_cases as cases;
use common::*;
use towa_node::runtime::firecracker::{self, Firecracker};
use towa_node::runtime::gvisor::{self, Gvisor};
use towa_node::runtime::oci::Oci;
use towa_node::runtime::thin::ThinPool;
use towa_node::runtime::thin_images::{Fetch, Fetched, LocalFiles, Resolved, ThinImages};
use towa_node::runtime::{ImageBackend, Runtime};
use towa_node_proto::v1::{CloseStdin, ExecStart, OciSource, exec_exit, exec_request};

const FC_CLASS: &str = "firecracker";
const GV_CLASS: &str = "gvisor";

fn gvisor_enabled() -> bool {
    let on = std::env::var("TOWA_GV_RUNSC").is_ok() && std::env::var("TOWA_GV_AGENT").is_ok();
    if !on {
        eprintln!("skipped: TOWA_GV_RUNSC and TOWA_GV_AGENT are not set");
    }
    on
}

fn env(name: &str) -> PathBuf {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is not set"))
        .into()
}

fn sh(cmd: &str) -> String {
    let out = Command::new("sh").args(["-c", cmd]).output().unwrap();
    assert!(
        out.status.success(),
        "{cmd}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Everything one run makes on the host, removed on drop.
struct Host {
    prefix: String,
    dir: PathBuf,
    /// Instead of TOWA_FC_INITRAMFS.
    initramfs: Option<PathBuf>,
}

impl Host {
    fn new() -> Self {
        cleanup_dead_runs();
        let prefix = format!("twt{}", std::process::id() % 100_000);
        let dir = PathBuf::from(format!("/var/tmp/towa-fc-test-{prefix}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("jail")).unwrap();
        std::fs::create_dir_all(dir.join("log")).unwrap();
        // gVisor's base_dir is given through a link: towa-node must not get
        // lost in it (it removes what it made there).
        std::fs::create_dir_all(dir.join("gvisor")).unwrap();
        std::os::unix::fs::symlink(dir.join("gvisor"), dir.join("gv-link")).unwrap();
        let host = Host {
            prefix,
            dir,
            initramfs: None,
        };
        let d = host.dir.display().to_string();
        sh(&format!(
            "truncate -s 64M {d}/meta.img && truncate -s 16G {d}/data.img"
        ));
        let meta = sh(&format!("losetup -f --show {d}/meta.img"));
        let data = sh(&format!("losetup -f --show --direct-io=on {d}/data.img"));
        let sectors = 16u64 * 1024 * 1024 * 1024 / 512;
        sh(&format!(
            "dmsetup create {}-pool --table '0 {sectors} thin-pool {meta} {data} 128 0'",
            host.prefix
        ));
        host
    }

    fn pool(&self) -> String {
        format!("{}-pool", self.prefix)
    }

    fn fc_config(&self) -> firecracker::Config {
        let bin = env("TOWA_FC_BIN");
        firecracker::Config {
            class: FC_CLASS.into(),
            firecracker: bin.join("firecracker"),
            jailer: bin.join("jailer"),
            kernel: env("TOWA_FC_KERNEL"),
            initramfs: self
                .initramfs
                .clone()
                .unwrap_or_else(|| env("TOWA_FC_INITRAMFS")),
            chroot_base: self.dir.join("jail"),
            log_dir: self.dir.join("log"),
            prefix: self.prefix.clone(),
            uid_base: 40_000,
            max_machines: 16,
            boot_timeout: Duration::from_secs(20),
            stop_timeout: Duration::from_secs(10),
            suspend_dir: self.dir.join("jail/suspended"),
            snapshot_editor: Some(env("TOWA_FC_BIN").join("snapshot-editor"))
                .filter(|p| p.exists()),
            snapshot_timeout: Duration::from_secs(120),
        }
    }

    fn gv_config(&self) -> gvisor::Config {
        gvisor::Config {
            class: GV_CLASS.into(),
            runsc: env("TOWA_GV_RUNSC"),
            agent: env("TOWA_GV_AGENT"),
            base_dir: self.dir.join("gv-link"),
            log_dir: self.dir.join("log"),
            prefix: self.prefix.clone(),
            max_machines: 16,
            boot_timeout: Duration::from_secs(20),
            stop_timeout: Duration::from_secs(10),
            snapshot_timeout: Duration::from_secs(120),
        }
    }

    /// The pid of the class's machine process in slot 1: Firecracker, or
    /// gVisor's Sentry. Empty if none runs.
    fn machine_pid(&self, class: &str) -> String {
        let p = &self.prefix;
        if class == FC_CLASS {
            sh(&format!("pgrep -f -- '[-]-id {p}-m' || true"))
        } else {
            let d = self.dir.display();
            sh(&format!(
                "pgrep -f -- '[r]unsc-sandbox.*{d}/gvisor/' || true"
            ))
        }
    }

    /// The machine's cgroup in slot 1.
    fn machine_cgroup(&self, class: &str) -> String {
        let letter = if class == FC_CLASS { 'm' } else { 'g' };
        format!("/sys/fs/cgroup/{p}/{p}-{letter}1", p = self.prefix)
    }

    /// What a stopped machine must not leave: netns, mounted disks.
    fn assert_no_leftovers(&self, what: &str) {
        let left = sh(&format!("ip netns list | grep '^{}-' || true", self.prefix));
        assert!(left.is_empty(), "{what}: netns stayed: {left}");
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap();
        let m = format!("{}/gvisor/m/", self.dir.display());
        assert!(
            !mounts.contains(&m),
            "{what}: a disk stayed mounted: {mounts}"
        );
        let c = format!("{}/log/", self.dir.display());
        assert!(
            !mounts.contains(&c),
            "{what}: a console stayed mounted: {mounts}"
        );
    }

    /// The pool's data blocks in use.
    fn used_blocks(&self) -> u64 {
        let status = sh(&format!("dmsetup status {}", self.pool()));
        // <start> <len> thin-pool <transaction> <meta used>/<total> <data used>/<total> ...
        let data = status.split_whitespace().nth(5).unwrap();
        data.split_once('/').unwrap().0.parse().unwrap()
    }

    /// The dm devices of this run, but the pool.
    fn volumes(&self) -> Vec<String> {
        sh("dmsetup ls")
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|n| n.starts_with(&format!("{}-t", self.prefix)))
            .map(str::to_owned)
            .collect()
    }

    /// Every console, live (on its tmpfs) or kept after teardown.
    fn console(&self) -> String {
        let mut out = String::new();
        for e in std::fs::read_dir(self.dir.join("log")).unwrap().flatten() {
            let p = if e.path().is_dir() {
                e.path().join("console")
            } else {
                e.path()
            };
            out += &format!("== {}\n", p.display());
            let text = std::fs::read(&p).unwrap_or_default();
            let tail = &text[text.len().saturating_sub(16 * 1024)..];
            out += &String::from_utf8_lossy(tail);
        }
        out
    }

    /// The live consoles' sizes on the host.
    fn console_sizes(&self) -> Vec<u64> {
        std::fs::read_dir(self.dir.join("log"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| std::fs::metadata(e.path().join("console")).ok())
            .map(|m| m.len())
            .collect()
    }
}

/// Removes everything a run with this prefix made.
fn cleanup(p: &str) {
    let run = |c: &str| {
        let _ = Command::new("sh").args(["-c", c]).status();
    };
    let dir = format!("/var/tmp/towa-fc-test-{p}");
    run(&format!("pkill -9 -f -- '[-]-id {p}-m' ; sleep 0.5"));
    run(&format!(
        "for c in /sys/fs/cgroup/{p}/{p}-g*/; do echo 1 > $c/cgroup.kill; done 2>/dev/null; sleep 0.5"
    ));
    run(&format!(
        "awk '{{print $2}}' /proc/mounts | grep '^{dir}/' | sort -r | xargs -r -n1 umount"
    ));
    run(&format!(
        "for d in $(dmsetup ls | awk '{{print $1}}' | grep '^{p}-t'); do dmsetup remove --retry $d; done"
    ));
    run(&format!("dmsetup remove --retry {p}-pool 2>/dev/null"));
    run(&format!(
        "for f in {dir}/meta.img {dir}/data.img; do for l in $(losetup -j $f | cut -d: -f1); do losetup -d $l; done; done 2>/dev/null"
    ));
    run(&format!(
        "for n in $(ip netns list | awk '{{print $1}}' | grep '^{p}-'); do ip netns del $n; done"
    ));
    run(&format!(
        "for c in /sys/fs/cgroup/{p}/*/; do rmdir $c; done 2>/dev/null; rmdir /sys/fs/cgroup/{p} 2>/dev/null"
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Cleans up after runs that were killed before their Drop ran.
fn cleanup_dead_runs() {
    let Ok(dirs) = std::fs::read_dir("/var/tmp") else {
        return;
    };
    for e in dirs.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(p) = name.strip_prefix("towa-fc-test-") else {
            continue;
        };
        let alive = p
            .strip_prefix("twt")
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| {
                n == std::process::id() % 100_000 || Path::new(&format!("/proc/{n}")).exists()
            });
        if !alive {
            cleanup(p);
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        cleanup(&self.prefix);
    }
}

struct Fc {
    host: Host,
    db: PathBuf,
    config: Config,
    node: Node,
    server: tokio::task::JoinHandle<()>,
    client: NodeClient<Channel>,
    data: Data,
}

fn fc_node_config() -> Config {
    Config {
        resync: Duration::from_millis(500),
        max_backoff: Duration::from_secs(2),
        ..Config::default()
    }
}

/// `file://` from the host for speed, anything else from its registry.
///
/// `file://PATH#TAG` stands for content named by a digest (as an OCI manifest is): it resolves
/// to `sha256:TAG`, so imports of one tag share. The fetches of each tag (of each path for a
/// plain `file://`) are counted in [`FETCHES`].
struct TestFetch;

static FETCHES: std::sync::Mutex<Vec<(String, u32)>> = std::sync::Mutex::new(Vec::new());

fn fetches(tag: &str) -> u32 {
    FETCHES
        .lock()
        .unwrap()
        .iter()
        .find(|(t, _)| t == tag)
        .map_or(0, |(_, n)| *n)
}

#[async_trait::async_trait]
impl Fetch for TestFetch {
    async fn resolve(&self, source: &OciSource) -> towa_node::runtime::Result<Option<Resolved>> {
        if let Some((_, tag)) = source
            .reference
            .strip_prefix("file://")
            .and_then(|r| r.split_once('#'))
        {
            return Ok(Some(Resolved {
                key: format!("test/{tag}"),
                digest: format!("sha256:{tag}"),
            }));
        }
        if source.reference.starts_with("file://") {
            return Ok(None);
        }
        Oci.resolve(source).await
    }

    async fn fetch(
        &self,
        source: &OciSource,
        pinned: Option<&str>,
        work: &Path,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> towa_node::runtime::Result<Fetched> {
        let Some(file) = source.reference.strip_prefix("file://") else {
            return Oci.fetch(source, pinned, work, progress).await;
        };
        let (path, tag) = file.split_once('#').unwrap_or((file, ""));
        {
            let counted = if tag.is_empty() { path } else { tag };
            let mut f = FETCHES.lock().unwrap();
            match f.iter_mut().find(|(t, _)| t == counted) {
                Some((_, n)) => *n += 1,
                None => f.push((counted.to_owned(), 1)),
            }
        }
        let plain = OciSource {
            reference: format!("file://{path}"),
            ..source.clone()
        };
        let mut fetched = LocalFiles.fetch(&plain, None, work, progress).await?;
        if !tag.is_empty() {
            fetched.digest = format!("sha256:{tag}");
        }
        Ok(fetched)
    }
}

async fn serve_fc(
    host: &Host,
    db: &Path,
    config: Config,
) -> (Node, tokio::task::JoinHandle<()>, NodeClient<Channel>, Data) {
    // Store first, so the node id exists before the pool is stamped.
    Store::open(db).unwrap().node_id().unwrap();
    let pool = Arc::new(
        ThinPool::open(&host.pool(), &host.prefix, db)
            .await
            .unwrap(),
    );
    let mut runtimes: Vec<Arc<dyn Runtime>> = vec![Arc::new(
        Firecracker::new(host.fc_config(), pool.clone(), db).unwrap(),
    )];
    if std::env::var("TOWA_GV_RUNSC").is_ok() && std::env::var("TOWA_GV_AGENT").is_ok() {
        runtimes.push(Arc::new(
            Gvisor::new(host.gv_config(), pool.clone(), db).unwrap(),
        ));
    }
    let images: Arc<dyn ImageBackend> = Arc::new(ThinImages::new(
        pool,
        Arc::new(TestFetch),
        host.dir.join("work"),
    ));
    serve_any(db, runtimes, images, config).await
}

impl Fc {
    async fn new() -> Self {
        Self::with_host(Host::new()).await
    }

    async fn with_host(host: Host) -> Self {
        Self::with_config(host, fc_node_config()).await
    }

    async fn with_config(host: Host, config: Config) -> Self {
        let db = host.dir.join("state.db");
        let (node, server, client, data) = serve_fc(&host, &db, config.clone()).await;
        Fc {
            host,
            db,
            config,
            node,
            server,
            client,
            data,
        }
    }

    /// A towa-node restart: new runtime objects, nothing kept in memory.
    async fn restart(&mut self) {
        self.node.shutdown();
        self.server.abort();
        let (node, server, client, data) =
            serve_fc(&self.host, &self.db, self.config.clone()).await;
        self.node = node;
        self.server = server;
        self.client = client;
        self.data = data;
    }

    async fn wait_for(
        &mut self,
        what: &str,
        secs: u64,
        f: impl Fn(&NodeState) -> bool,
    ) -> NodeState {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let s = self
                .client
                .get_state(GetStateRequest {})
                .await
                .unwrap()
                .into_inner();
            if f(&s) {
                return s;
            }
            if tokio::time::Instant::now() > deadline {
                panic!(
                    "timed out waiting for {what}: {s:#?}\n{}",
                    self.host.console()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn wait_machine(&mut self, id: &str, what: &str, f: impl Fn(&MachineStatus) -> bool) {
        self.wait_for(what, 60, |s| machine(s, id).is_some_and(&f))
            .await;
    }

    async fn put(&mut self, spec: MachineSpec) {
        self.client
            .put_machine(PutMachineRequest { spec: Some(spec) })
            .await
            .unwrap();
    }
}

fn fc_spec(id: &str, generation: u64, desired: DesiredState) -> MachineSpec {
    class_spec(FC_CLASS, id, generation, desired)
}

fn class_spec(class: &str, id: &str, generation: u64, desired: DesiredState) -> MachineSpec {
    MachineSpec {
        runtime_class: class.into(),
        resources: Some(Resources {
            vcpus: 1,
            memory_bytes: 512 * MIB,
            disk_bytes: 4096 * MIB,
        }),
        ..spec(id, generation, desired)
    }
}

#[tokio::test]
async fn a_firecracker_machine_lives_its_whole_life() {
    if !enabled() {
        return;
    }
    lives_its_whole_life(FC_CLASS).await;
}

#[tokio::test]
async fn a_gvisor_machine_lives_its_whole_life() {
    if !enabled() || !gvisor_enabled() {
        return;
    }
    lives_its_whole_life(GV_CLASS).await;
}

/// One machine of `class`, from import to deletion, with what goes wrong on
/// the way: a towa-node restart, a crash, a hang.
async fn lives_its_whole_life(class: &'static str) {
    let mut h = Fc::new().await;
    let spec = |generation, desired| class_spec(class, "m", generation, desired);

    // Import.
    let image = env("TOWA_FC_IMAGE");
    h.client
        .start_operation(StartOperationRequest {
            id: "import-img".into(),
            spec: Some(import_op("img", &format!("file://{}", image.display()))),
        })
        .await
        .unwrap();
    h.wait_for("the import", 120, |s| {
        s.images
            .iter()
            .any(|i| i.id == "img" && i.state() == ImageState::Ready)
    })
    .await;
    assert!(
        h.host.volumes().is_empty(),
        "the image volume stays inactive"
    );

    // Create and start.
    let t0 = std::time::Instant::now();
    h.put(spec(1, DesiredState::Running)).await;
    h.wait_machine("m", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    eprintln!("create and boot: {:?}", t0.elapsed());

    // Exec in the Image.
    let mut s = open(&mut h.data, start("m", &["cat", "/etc/os-release"]))
        .await
        .unwrap();
    s.started().await;
    let r = s.read_to_exit().await;
    assert!(r.stdout_text().contains("Ubuntu"), "{r:?}");
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)));

    // The machine runs in its cgroup with the memory ceiling, out of the
    // host's netns.
    let pid = h.host.machine_pid(class);
    assert!(!pid.is_empty(), "no machine process");
    let cg = h.host.machine_cgroup(class);
    assert_eq!(
        std::fs::read_to_string(format!("{cg}/memory.max"))
            .unwrap()
            .trim(),
        ((512 + 64) * MIB).to_string()
    );
    assert!(
        std::fs::read_to_string(format!("{cg}/cgroup.procs"))
            .unwrap()
            .lines()
            .any(|l| l == pid),
        "{pid} is not in {cg}"
    );
    let ns = |p: String| std::fs::read_link(p).unwrap();
    assert_ne!(
        ns(format!("/proc/{pid}/ns/net")),
        ns("/proc/1/ns/net".into()),
        "the machine is in the host's netns"
    );
    if class == FC_CLASS {
        use std::os::unix::fs::MetadataExt;
        let ino = |p: String| std::fs::metadata(p).unwrap().ino();
        assert_eq!(
            ino(format!("/proc/{pid}/ns/net")),
            ino(format!("/var/run/netns/{}-m1", h.host.prefix)),
            "the VM is not in its jail's netns"
        );
    }

    // What the guest sees of its resources, and the machine's interfaces.
    let seen = exec_out(&mut h, &["sh", "-c", "nproc; grep MemTotal /proc/meminfo"]).await;
    let ifaces = std::fs::read_to_string(format!("/proc/{pid}/net/dev")).unwrap();
    let names: Vec<&str> = ifaces
        .lines()
        .skip(2)
        .filter_map(|l| l.split(':').next().map(str::trim))
        .collect();
    assert_eq!(names, ["lo"], "{class}: the machine's netns holds more");
    let mut seen = seen.lines();
    let nproc: u32 = seen.next().unwrap().parse().unwrap();
    let mem_kib: u64 = seen
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    eprintln!("{class}: the guest sees {nproc} CPUs and {mem_kib} KiB");
    if class == FC_CLASS {
        assert_eq!(nproc, 1);
        // The guest kernel keeps some for itself.
        assert!(
            (400 * 1024..=512 * 1024).contains(&mem_kib),
            "{mem_kib} KiB"
        );
    } else {
        // runsc reports at least 2 CPUs (--cpu-num-from-quota); the quota
        // still holds it to one.
        assert_eq!(nproc, 2);
        assert_eq!(mem_kib, 512 * 1024, "the guest's memory is not as declared");
    }

    // The exec contract, in the VM.
    cases::all(&mut h.data, "m").await;
    // Not in `all`: an older agent (below) does not list.
    cases::execs_are_listed_newest_first(&mut h.data, "m").await;
    // Port forwarding to the machine's loopback (an older agent, below, cannot).
    common::port::all(&mut h.data, "m").await;

    // The guest writes its console full: the host keeps at most the
    // console's tmpfs, and the machine goes on (gVisor: PID 1's stdout;
    // Firecracker: the serial port).
    let before = h.host.machine_pid(class);
    let target = if class == FC_CLASS {
        "/dev/console"
    } else {
        "/proc/1/fd/1"
    };
    exec_out(
        &mut h,
        &[
            "sh",
            "-c",
            &format!(
                "head -c 8388608 /dev/zero | tr '\\0' x | timeout 120 dd of={target} bs=4k status=progress; true"
            ),
        ],
    )
    .await;
    let sizes = h.host.console_sizes();
    eprintln!("{class}: consoles after 8 MiB written: {sizes:?}");
    assert!(
        !sizes.is_empty()
            && sizes.iter().all(|s| *s <= 4 * 1024 * 1024)
            && sizes.iter().any(|s| *s > 3 * 1024 * 1024),
        "{class}: consoles {sizes:?}"
    );
    assert_eq!(
        h.host.machine_pid(class),
        before,
        "{class}: a full console took the machine down"
    );
    assert_eq!(exec_out(&mut h, &["echo", "still"]).await, "still\n");

    // A PTY opens and becomes a controlling terminal (what PTY sessions
    // rely on): util-linux's script runs a shell on a new one.
    let pty = exec_out(
        &mut h,
        &[
            "script",
            "-qec",
            "tty; test -t 0 && echo ctty; ps -o tty= -p $$",
            "/dev/null",
        ],
    )
    .await;
    eprintln!("{class}: pty: {pty:?}");
    assert!(
        pty.contains("/dev/pts/") && pty.contains("ctty") && pty.contains("pts/"),
        "{class}: {pty:?}"
    );

    // Users from the Image's passwd.
    let as_user = |user: &str| {
        exec_request::Msg::Start(ExecStart {
            machine_id: "m".into(),
            argv: vec!["id".into(), "-u".into()],
            user: user.into(),
            ..Default::default()
        })
    };
    let mut s = open(&mut h.data, as_user("nobody")).await.unwrap();
    s.started().await;
    assert_eq!(s.read_to_exit().await.stdout_text(), "65534\n");
    let mut s = open(&mut h.data, as_user("")).await.unwrap();
    s.started().await;
    assert_eq!(s.read_to_exit().await.stdout_text(), "0\n");
    let e = open(&mut h.data, as_user("no-such-user"))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::SpawnFailed);

    // Orphans are reaped: no zombie stays.
    let mut s = open(
        &mut h.data,
        start("m", &["sh", "-c", "sleep 0.2 >/dev/null 2>&1 & exit 0"]),
    )
    .await
    .unwrap();
    s.started().await;
    s.read_to_exit().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut s = open(
        &mut h.data,
        start(
            "m",
            &[
                "sh",
                "-c",
                "grep -l '^State:.*Z' /proc/[0-9]*/status | wc -l",
            ],
        ),
    )
    .await
    .unwrap();
    s.started().await;
    assert_eq!(
        s.read_to_exit().await.stdout_text().trim(),
        "0",
        "zombies stay"
    );

    // The disk was grown to disk_bytes.
    let mut s = open(
        &mut h.data,
        start("m", &["df", "-B1M", "--output=size", "/"]),
    )
    .await
    .unwrap();
    s.started().await;
    let r = s.read_to_exit().await;
    let size: u64 = r
        .stdout_text()
        .lines()
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(size > 3500, "the root filesystem is {size} MiB");

    // An exec outlives a towa-node restart, and the machine is adopted.
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    let id = s.started().await;
    s.stdin("x\n").await;
    s.read_until(|r| r.stdout_text() == "x\n").await;
    drop(s);
    h.restart().await;
    h.wait_machine("m", "adopted", |m| m.phase() == Phase::Running)
        .await;
    let mut s = open(&mut h.data, attach("m", &id, 2, 0)).await.unwrap();
    s.stdin("y\n").await;
    s.read_until(|r| r.stdout_text() == "y\n").await;
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );

    // Stopping ends open streams as the guest going away.
    let mut s = open(&mut h.data, start("m", &["cat"])).await.unwrap();
    s.started().await;
    h.put(spec(2, DesiredState::Stopped)).await;
    let e = s.next().await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::GuestUnreachable);
    h.wait_machine("m", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    assert!(
        h.host.volumes().is_empty(),
        "a stopped machine's disk is inactive"
    );

    // What was written survives a stop and a start: Shutdown writes the
    // filesystem out (no sync here on purpose).
    h.put(spec(3, DesiredState::Running)).await;
    h.wait_machine("m", "running again", |m| reconciled(m, 3, Phase::Running))
        .await;
    let mut s = open(
        &mut h.data,
        start("m", &["sh", "-c", "echo kept > /root/f"]),
    )
    .await
    .unwrap();
    s.started().await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );
    h.put(spec(4, DesiredState::Stopped)).await;
    h.wait_machine("m", "stopped", |m| reconciled(m, 4, Phase::Stopped))
        .await;
    h.put(spec(5, DesiredState::Running)).await;
    h.wait_machine("m", "running", |m| reconciled(m, 5, Phase::Running))
        .await;
    // The clean stop left the filesystem clean: no journal recovery (the
    // guest kernel's log; gVisor has none).
    if class == FC_CLASS {
        let mut s = open(
            &mut h.data,
            start(
                "m",
                &["sh", "-c", "dmesg | grep -c 'recovery complete' || true"],
            ),
        )
        .await
        .unwrap();
        s.started().await;
        assert_eq!(
            s.read_to_exit().await.stdout_text().trim(),
            "0",
            "the filesystem was not unmounted cleanly"
        );
    }
    let mut s = open(&mut h.data, start("m", &["cat", "/root/f"]))
        .await
        .unwrap();
    s.started().await;
    assert_eq!(s.read_to_exit().await.stdout_text(), "kept\n");

    // Memory: writing four times the memory to the disk is fine. A process
    // that wants twice the memory: see below, per class.
    let before = h.host.machine_pid(class);
    let secs = exec_out(
        &mut h,
        &[
            "sh",
            "-c",
            "t0=$(date +%s); dd if=/dev/zero of=/root/big bs=1M count=2048 status=progress && (while sleep 1; do echo syncing >&2; done & sync; kill $!) && rm /root/big; echo $(( $(date +%s) - t0 ))",
        ],
    )
    .await;
    eprintln!("{class}: 2 GiB written and synced in {}s", secs.trim());
    assert_eq!(
        h.host.machine_pid(class),
        before,
        "writing a large file took the machine down"
    );
    let mut s = open(
        &mut h.data,
        start(
            "m",
            &["perl", "-e", "my $x = 'a' x (1 << 30); print length $x"],
        ),
    )
    .await
    .unwrap();
    s.started().await;
    if class == FC_CLASS {
        // The guest kernel refuses the memory: the process ends (perl's
        // ENOMEM), the VM stays.
        let r = s.read_to_exit().await;
        assert_ne!(r.exit, Some(exec_exit::Status::Code(0)), "{r:?}");
        assert_eq!(
            h.host.machine_pid(class),
            before,
            "a hungry process took the machine down"
        );
    } else {
        // The sandbox as a whole goes over its cgroup's ceiling and the
        // host's OOM killer ends the Sentry: the machine falls over, and
        // towa-node starts it again (a property of the gVisor class).
        let e = loop {
            match s.next().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("the stream ended without the machine going"),
                Err(e) => break e,
            }
        };
        assert_eq!(e.kind(), ErrorKind::GuestUnreachable);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let now = h.host.machine_pid(class);
            if !now.is_empty() && now != before {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "not started again");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        h.wait_for("restarted after the OOM kill", 60, |s| {
            machine(s, "m").is_some_and(|m| m.phase() == Phase::Running && m.error.is_none())
        })
        .await;
    }
    exec_out(&mut h, &["true"]).await;

    // A VM killed behind towa-node's back is started again.
    let old = h.host.machine_pid(class);
    sh(&format!("kill -9 {old}"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let now = h.host.machine_pid(class);
        if !now.is_empty() && now != old {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "not started again\n{}",
            h.host.console()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    h.wait_for("restarted after a crash", 60, |s| {
        machine(s, "m").is_some_and(|m| m.phase() == Phase::Running && m.error.is_none())
    })
    .await;
    let mut s = open(&mut h.data, start("m", &["true"])).await.unwrap();
    s.started().await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );

    // A VM that died, declared stopped at once: what it left goes too.
    sh(&format!("kill -9 {}", h.host.machine_pid(class)));
    h.put(spec(6, DesiredState::Stopped)).await;
    h.wait_machine("m", "a dead VM stopped", |m| {
        reconciled(m, 6, Phase::Stopped)
    })
    .await;
    assert!(
        h.host.volumes().is_empty(),
        "a dead VM's disk stayed active"
    );
    h.host.assert_no_leftovers("a dead machine");
    h.put(spec(7, DesiredState::Running)).await;
    h.wait_machine("m", "running", |m| reconciled(m, 7, Phase::Running))
        .await;

    // A VM that hangs is still stopped, within the stop deadline.
    sh(&format!("kill -STOP {}", h.host.machine_pid(class)));
    let t0 = std::time::Instant::now();
    h.put(spec(8, DesiredState::Stopped)).await;
    h.wait_machine("m", "a hung VM stopped", |m| {
        reconciled(m, 8, Phase::Stopped)
    })
    .await;
    eprintln!("stopping a hung VM: {:?}", t0.elapsed());
    assert!(t0.elapsed() < Duration::from_secs(30));

    // Delete, forget, delete the image: nothing of the run stays.
    h.put(MachineSpec {
        id: "m".into(),
        generation: 9,
        desired: DesiredState::Deleted as i32,
        ..Default::default()
    })
    .await;
    h.wait_machine("m", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    h.client
        .forget_machine(ForgetMachineRequest { id: "m".into() })
        .await
        .unwrap();
    h.client
        .start_operation(StartOperationRequest {
            id: "delete-img".into(),
            spec: Some(delete_op("img")),
        })
        .await
        .unwrap();
    h.wait_for("the image deletion", 30, |s| s.images.is_empty())
        .await;
    assert!(h.host.volumes().is_empty());
    let status = sh(&format!("dmsetup status {}", h.host.pool()));
    let used: u64 = status
        .split_whitespace()
        .nth(5)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(used, 0, "the pool still holds data: {status}");
    h.host.assert_no_leftovers("after deletion");
}

fn enabled() -> bool {
    if std::env::var("TOWA_FC_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: TOWA_FC_TEST is not 1");
        return false;
    }
    true
}

async fn exec_out(h: &mut Fc, argv: &[&str]) -> String {
    exec_on(h, "m", argv).await
}

async fn exec_on(h: &mut Fc, id: &str, argv: &[&str]) -> String {
    let mut s = open(&mut h.data, start(id, argv)).await.unwrap();
    s.started().await;
    // On a failure, the guest's console says what the guest saw.
    let r = match tokio::spawn(async move { s.read_to_exit().await }).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{argv:?} failed; the console:\n{}", h.host.console());
            std::panic::resume_unwind(e.into_panic());
        }
    };
    assert_eq!(r.exit, Some(exec_exit::Status::Code(0)), "{argv:?}: {r:?}");
    r.stdout_text()
}

async fn import(h: &mut Fc, image_id: &str, reference: &str) -> towa_node_proto::v1::Image {
    h.client
        .start_operation(StartOperationRequest {
            id: format!("import-{image_id}"),
            spec: Some(import_op(image_id, reference)),
        })
        .await
        .unwrap();
    let s = h
        .wait_for("the import", 600, |s| {
            s.images
                .iter()
                .any(|i| i.id == image_id && i.state() == ImageState::Ready)
                || op(s, &format!("import-{image_id}")).is_some_and(|o| o.error.is_some())
        })
        .await;
    if let Some(e) = op(&s, &format!("import-{image_id}")).and_then(|o| o.error.clone()) {
        panic!("importing {reference}: {e:?}");
    }
    s.images.into_iter().find(|i| i.id == image_id).unwrap()
}

/// Images from registries: Docker Hub (with its anonymous token) and, when
/// TOWA_FC_REGISTRY_IMAGE names one (scripts/fc-test/registry.sh), an image
/// with a file capability and a default user.
#[tokio::test]
async fn images_from_registries_boot_with_their_attributes() {
    if !enabled() {
        return;
    }
    let mut h = Fc::new().await;

    // Docker Hub only on request: anonymous pulls are rate-limited per IP.
    if std::env::var("TOWA_FC_HUB").as_deref() == Ok("1") {
        hub(&mut h).await;
    }

    let Ok(reference) = std::env::var("TOWA_FC_REGISTRY_IMAGE") else {
        eprintln!("skipped the capability image: TOWA_FC_REGISTRY_IMAGE is not set");
        return;
    };
    let img = import(&mut h, "caps", &reference).await;
    assert_eq!(img.user, "nobody:nogroup");
    assert!(img.digest.starts_with("sha256:"), "{img:?}");
    // The same reference again: asked of the registry, and shares what it names.
    let before = h.host.used_blocks();
    let again = import(&mut h, "caps-again", &reference).await;
    assert_eq!(
        (&again.digest, again.size_bytes, &again.user),
        (&img.digest, img.size_bytes, &img.user)
    );
    let grew = h.host.used_blocks() - before;
    assert!(grew < 16, "the second import took {grew} blocks of its own");
    let mut classes = vec![(FC_CLASS, "c")];
    if gvisor_enabled() {
        classes.push((GV_CLASS, "cg"));
    }
    for (class, id) in classes {
        h.put(MachineSpec {
            image_id: "caps".into(),
            ..class_spec(class, id, 1, DesiredState::Running)
        })
        .await;
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
        // The image's default user and group, unless the exec names one.
        assert_eq!(
            exec_on(&mut h, id, &["sh", "-c", "echo $(id -u) $(id -g)"]).await,
            "65534 65534\n",
            "{class}"
        );
        // setuid binaries raise the user (sudo works).
        assert_eq!(
            exec_on(&mut h, id, &["/usr/local/bin/suid-id", "-u"]).await,
            "0\n",
            "{class}: setuid did not work"
        );
        let mut s = open(
            &mut h.data,
            exec_request::Msg::Start(ExecStart {
                machine_id: id.into(),
                argv: vec!["getcap".into(), "/usr/local/bin/capsleep".into()],
                user: "root".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        s.started().await;
        let caps = s.read_to_exit().await.stdout_text();
        assert!(
            caps.contains("cap_net_raw"),
            "{class}: the file capability was lost: {caps:?}"
        );
    }
    // 100 000 small files fit.
    let mut s = open(&mut h.data, start("c", &["sh", "-c", "ls /many | wc -l"]))
        .await
        .unwrap();
    s.started().await;
    assert_eq!(s.read_to_exit().await.stdout_text().trim(), "100000");
}

async fn hub(h: &mut Fc) {
    let img = import(h, "hub", "docker.io/library/ubuntu:24.04").await;
    assert!(img.digest.starts_with("sha256:"), "{img:?}");
    assert_eq!(img.user, "");
    h.put(MachineSpec {
        image_id: "hub".into(),
        ..fc_spec("m", 1, DesiredState::Running)
    })
    .await;
    h.wait_machine("m", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    assert!(
        exec_out(h, &["cat", "/etc/os-release"])
            .await
            .contains("Ubuntu")
    );
    assert_eq!(exec_out(h, &["id", "-u"]).await, "0\n");
    h.put(MachineSpec {
        id: "m".into(),
        generation: 2,
        desired: DesiredState::Deleted as i32,
        ..Default::default()
    })
    .await;
    h.wait_machine("m", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
}

/// The daemon itself: killed with SIGKILL, it leaves its VMs running, and
/// the next one adopts them without starting them again.
#[tokio::test]
async fn the_daemon_leaves_its_machines_running_when_killed() {
    if !enabled() {
        return;
    }
    let (Ok(bin), Ok(reference)) = (
        std::env::var("TOWA_NODE_BIN"),
        std::env::var("TOWA_FC_REGISTRY_IMAGE"),
    ) else {
        eprintln!("skipped: TOWA_NODE_BIN or TOWA_FC_REGISTRY_IMAGE is not set");
        return;
    };
    let host = Host::new();
    let free = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    };
    let (listen, data_listen) = (free(), free());
    let public_key = towa_node_proto::data_token::public_key_string(&public_key());
    let bin_dir = env("TOWA_FC_BIN");
    let config = format!(
        r#"
state_dir = "{d}/state"
listen = "{listen}"
data_listen = "{data_listen}"
data_public_keys = ["{public_key}"]
prefix = "{p}"
[capacity]
vcpus = 4
memory_mib = 4096
disk_gib = 16
machines = 8
[thin]
pool = "{pool}"
[firecracker]
firecracker = "{b}/firecracker"
jailer = "{b}/jailer"
kernel = "{k}"
initramfs = "{i}"
chroot_base = "{d}/jail"
log_dir = "{d}/log"
uid_base = 40000
"#,
        d = host.dir.display(),
        p = host.prefix,
        pool = host.pool(),
        b = bin_dir.display(),
        k = env("TOWA_FC_KERNEL").display(),
        i = env("TOWA_FC_INITRAMFS").display(),
    );
    let gv = gvisor_enabled();
    let config = if gv {
        format!(
            r#"{config}
[gvisor]
runsc = "{r}"
agent = "{a}"
base_dir = "{d}/gv-link"
log_dir = "{d}/log"
"#,
            r = env("TOWA_GV_RUNSC").display(),
            a = env("TOWA_GV_AGENT").display(),
            d = host.dir.display(),
        )
    } else {
        config
    };
    std::fs::write(host.dir.join("towa-node.toml"), config).unwrap();
    let spawn = || {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(host.dir.join("towa-node.log"))
            .unwrap();
        Command::new(&bin)
            .arg(host.dir.join("towa-node.toml"))
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap()
    };
    let connect = || async {
        for _ in 0..100 {
            if let Ok(ch) = Channel::from_shared(format!("http://{listen}"))
                .unwrap()
                .connect()
                .await
                && let Ok(dch) = Channel::from_shared(format!("http://{data_listen}"))
                    .unwrap()
                    .connect()
                    .await
            {
                let mut client = NodeClient::new(ch);
                let Ok(hello) = client.hello(HelloRequest::default()).await else {
                    continue;
                };
                let data = Data {
                    client: DataClient::new(dch),
                    node_id: hello.into_inner().node_id,
                };
                return (client, data);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "towa-node did not come up:\n{}",
            std::fs::read_to_string(host.dir.join("towa-node.log")).unwrap_or_default()
        );
    };
    let wait = |client: &mut NodeClient<Channel>,
                what: &'static str,
                f: Box<dyn Fn(&NodeState) -> bool>| {
        let mut client = client.clone();
        let log = host.dir.join("towa-node.log");
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
            loop {
                let s = client
                    .get_state(GetStateRequest {})
                    .await
                    .unwrap()
                    .into_inner();
                if f(&s) {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {what}: {s:#?}\n{}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };

    let mut daemon = spawn();
    let (mut client, _) = connect().await;
    client
        .start_operation(StartOperationRequest {
            id: "import".into(),
            spec: Some(import_op("img", &reference)),
        })
        .await
        .unwrap();
    // Killed in the middle of the import: the next towa-node resumes it and
    // clears what the dead one left (a mounted filesystem among it).
    tokio::time::sleep(Duration::from_millis(1500)).await;
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let mut daemon = spawn();
    let (mut client, _) = connect().await;
    wait(
        &mut client,
        "the import",
        Box::new(|s| {
            s.images
                .iter()
                .any(|i| i.id == "img" && i.state() == ImageState::Ready)
        }),
    )
    .await;
    let work = host.dir.join("state/work").display().to_string();
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap();
    assert!(
        !mounts.contains(&work),
        "an import's mount stayed: {mounts}"
    );
    let loops = sh("losetup -a");
    assert!(
        !loops.contains(&work),
        "an import's loop device stayed: {loops}"
    );
    client
        .put_machine(PutMachineRequest {
            spec: Some(fc_spec("m", 1, DesiredState::Running)),
        })
        .await
        .unwrap();
    if gv {
        client
            .put_machine(PutMachineRequest {
                spec: Some(MachineSpec {
                    image_id: "img".into(),
                    ..class_spec(GV_CLASS, "g", 1, DesiredState::Running)
                }),
            })
            .await
            .unwrap();
    }
    // Killed in the middle of creating and starting them: the next
    // towa-node finishes the job, whatever was left half-done.
    tokio::time::sleep(Duration::from_millis(400)).await;
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let mut daemon = spawn();
    let (mut client, mut data) = connect().await;
    wait(
        &mut client,
        "running",
        Box::new(|s| machine(s, "m").is_some_and(|m| reconciled(m, 1, Phase::Running))),
    )
    .await;
    let open_tok = |data: &mut Data, first| {
        let mut data = data.clone();
        async move { open(&mut data, first).await }
    };
    let mut s = open_tok(&mut data, start("m", &["cat"])).await.unwrap();
    let id = s.started().await;
    s.stdin("x\n").await;
    s.read_until(|r| r.stdout_text() == "x\n").await;
    drop(s);
    let find = format!("pgrep -f -- '[-]-id {}-m' || true", host.prefix);
    let vm = sh(&find);
    assert!(!vm.is_empty());
    // And the gVisor machine beside it, from the real binary's [gvisor].
    let mut sentry = String::new();
    if gv {
        wait(
            &mut client,
            "g running",
            Box::new(|s| machine(s, "g").is_some_and(|m| reconciled(m, 1, Phase::Running))),
        )
        .await;
        sentry = host.machine_pid(GV_CLASS);
        assert!(!sentry.is_empty());
    }

    // SIGKILL: no chance to clean up anything.
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(sh(&find), vm, "the VM did not outlive towa-node");
    assert_eq!(
        host.machine_pid(GV_CLASS),
        sentry,
        "the sandbox did not outlive towa-node"
    );

    let mut daemon = spawn();
    let (mut client, mut data) = connect().await;
    wait(
        &mut client,
        "adopted",
        Box::new(|s| machine(s, "m").is_some_and(|m| m.phase() == Phase::Running)),
    )
    .await;
    let mut s = open_tok(&mut data, attach("m", &id, 2, 0)).await.unwrap();
    s.stdin("y\n").await;
    s.read_until(|r| r.stdout_text() == "y\n").await;
    s.send(exec_request::Msg::CloseStdin(CloseStdin {})).await;
    assert_eq!(
        s.read_to_exit().await.exit,
        Some(exec_exit::Status::Code(0))
    );
    assert_eq!(sh(&find), vm, "the VM was started again instead of adopted");
    if gv {
        wait(
            &mut client,
            "g adopted",
            Box::new(|s| machine(s, "g").is_some_and(|m| m.phase() == Phase::Running)),
        )
        .await;
        let mut s = open_tok(&mut data, start("g", &["true"])).await.unwrap();
        s.started().await;
        assert_eq!(
            s.read_to_exit().await.exit,
            Some(exec_exit::Status::Code(0))
        );
        assert_eq!(
            host.machine_pid(GV_CLASS),
            sentry,
            "the sandbox was started again"
        );
    }

    sh(&format!("kill -TERM {}", daemon.id()));
    daemon.wait().unwrap();
    assert_eq!(sh(&find), vm, "stopping towa-node stopped the VM");

    // A towa-node that is not the VM's parent stops and deletes it.
    let mut daemon = spawn();
    let (mut client, _) = connect().await;
    client
        .put_machine(PutMachineRequest {
            spec: Some(fc_spec("m", 2, DesiredState::Stopped)),
        })
        .await
        .unwrap();
    wait(
        &mut client,
        "stopped",
        Box::new(|s| machine(s, "m").is_some_and(|m| reconciled(m, 2, Phase::Stopped))),
    )
    .await;
    assert!(sh(&find).is_empty(), "the VM still runs");
    if gv {
        for (generation, desired, phase) in [
            (2, DesiredState::Stopped, Phase::Stopped),
            (3, DesiredState::Deleted, Phase::Deleted),
        ] {
            client
                .put_machine(PutMachineRequest {
                    spec: Some(MachineSpec {
                        image_id: "img".into(),
                        ..class_spec(GV_CLASS, "g", generation, desired)
                    }),
                })
                .await
                .unwrap();
            wait(
                &mut client,
                "g stopped, then deleted",
                Box::new(move |s| machine(s, "g").is_some_and(|m| m.phase() == phase)),
            )
            .await;
        }
        assert!(
            host.machine_pid(GV_CLASS).is_empty(),
            "the sandbox still runs"
        );
        host.assert_no_leftovers("g deleted by another towa-node");
    }
    assert!(
        host.volumes().is_empty(),
        "a stopped machine's disk is active"
    );
    client
        .put_machine(PutMachineRequest {
            spec: Some(MachineSpec {
                id: "m".into(),
                generation: 3,
                desired: DesiredState::Deleted as i32,
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    wait(
        &mut client,
        "deleted",
        Box::new(|s| machine(s, "m").is_some_and(|m| m.phase() == Phase::Deleted)),
    )
    .await;
    let left = sh(&format!("ip netns list | grep '^{}-' || true", host.prefix));
    assert!(left.is_empty(), "netns left: {left}");
    sh(&format!("kill -TERM {}", daemon.id()));
    daemon.wait().unwrap();
}

/// Docker inside a machine: dockerd starts (cgroup2, overlayfs, iptables in
/// the guest kernel), runs a container and builds an image. Stage 1a
/// machines have no network, so the image brings what it needs.
#[tokio::test]
async fn docker_runs_inside_a_machine() {
    if !enabled() {
        return;
    }
    let Ok(reference) = std::env::var("TOWA_FC_REGISTRY_IMAGE") else {
        eprintln!("skipped: TOWA_FC_REGISTRY_IMAGE is not set");
        return;
    };
    let reference = reference.replace("/caps:", "/docker:");
    let mut h = Fc::new().await;
    import(&mut h, "docker", &reference).await;
    h.put(MachineSpec {
        image_id: "docker".into(),
        resources: Some(Resources {
            vcpus: 2,
            memory_bytes: 2048 * MIB,
            disk_bytes: 8192 * MIB,
        }),
        ..fc_spec("m", 1, DesiredState::Running)
    })
    .await;
    h.wait_machine("m", "running", |m| reconciled(m, 1, Phase::Running))
        .await;

    exec_out(
        &mut h,
        &["sh", "-c", "dockerd >/var/log/dockerd.log 2>&1 &"],
    )
    .await;
    let mut up = false;
    for _ in 0..60 {
        let mut s = open(
            &mut h.data,
            start(
                "m",
                &[
                    "docker",
                    "info",
                    "--format",
                    "{{.Driver}} {{.CgroupVersion}}",
                ],
            ),
        )
        .await
        .unwrap();
        s.started().await;
        let r = s.read_to_exit().await;
        if r.exit == Some(exec_exit::Status::Code(0)) {
            eprintln!("docker: {}", r.stdout_text().trim());
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if !up {
        let log = exec_out(&mut h, &["cat", "/var/log/dockerd.log"]).await;
        panic!("dockerd did not come up:\n{log}");
    }

    // A container from a local tar, on the default bridge.
    let script = "set -e; mkdir -p /ctx/bin; cp /bin/busybox /ctx/bin/; \
        tar -C /ctx -c . | docker import - local/busybox >/dev/null; \
        docker run --rm local/busybox /bin/busybox echo hello-from-a-container";
    let mut s = open(&mut h.data, start("m", &["sh", "-c", script]))
        .await
        .unwrap();
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(
        r.exit,
        Some(exec_exit::Status::Code(0)),
        "docker run: {r:?}"
    );
    assert!(r.stdout_text().contains("hello-from-a-container"), "{r:?}");

    // A build with BuildKit.
    let script = "set -e; cd /ctx; \
        printf 'FROM local/busybox\\nRUN [\"/bin/busybox\", \"sh\", \"-c\", \"echo built > /built\"]\\n' > Dockerfile; \
        docker build -q -t local/built . >/dev/null; \
        docker run --rm local/built /bin/busybox cat /built";
    let mut s = open(&mut h.data, start("m", &["sh", "-c", script]))
        .await
        .unwrap();
    s.started().await;
    let r = s.read_to_exit().await;
    assert_eq!(
        r.exit,
        Some(exec_exit::Status::Code(0)),
        "docker build: {r:?}"
    );
    assert_eq!(r.stdout_text().trim(), "built");

    // Stopped with a container running whose PID 1 ignores SIGTERM: the
    // filesystem still goes down clean, and what Docker kept is there.
    exec_out(
        &mut h,
        &[
            "docker",
            "run",
            "-d",
            "local/busybox",
            "/bin/busybox",
            "sleep",
            "1000",
        ],
    )
    .await;
    let docker_spec = |generation, desired| MachineSpec {
        image_id: "docker".into(),
        resources: Some(Resources {
            vcpus: 2,
            memory_bytes: 2048 * MIB,
            disk_bytes: 8192 * MIB,
        }),
        ..fc_spec("m", generation, desired)
    };
    h.put(docker_spec(2, DesiredState::Stopped)).await;
    h.wait_machine("m", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    h.put(docker_spec(3, DesiredState::Running)).await;
    h.wait_machine("m", "running again", |m| reconciled(m, 3, Phase::Running))
        .await;
    let recovered = exec_out(
        &mut h,
        &["sh", "-c", "dmesg | grep -c 'recovery complete' || true"],
    )
    .await;
    assert_eq!(
        recovered.trim(),
        "0",
        "the filesystem was not unmounted cleanly"
    );
    exec_out(
        &mut h,
        &["sh", "-c", "dockerd >/var/log/dockerd.log 2>&1 &"],
    )
    .await;
    let mut images = String::new();
    for _ in 0..60 {
        let mut s = open(
            &mut h.data,
            start("m", &["docker", "images", "--format", "{{.Repository}}"]),
        )
        .await
        .unwrap();
        s.started().await;
        let r = s.read_to_exit().await;
        if r.exit == Some(exec_exit::Status::Code(0)) {
            images = r.stdout_text();
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        images.contains("local/built"),
        "Docker's images are gone: {images:?}"
    );
}

/// An older towa-guest-agent with this towa-node: a machine restored from a
/// snapshot keeps the agent it had. TOWA_FC_INITRAMFS_OLD is the initramfs
/// built from an older version (scripts/fc-test.sh with TOWA_OLD_AGENT_REF).
#[tokio::test]
async fn an_older_guest_agent_still_works() {
    if !enabled() {
        return;
    }
    let Ok(old) = std::env::var("TOWA_FC_INITRAMFS_OLD") else {
        eprintln!("skipped: TOWA_FC_INITRAMFS_OLD is not set");
        return;
    };
    let mut host = Host::new();
    host.initramfs = Some(old.into());
    let mut h = Fc::with_host(host).await;
    let image = env("TOWA_FC_IMAGE");
    import(&mut h, "img", &format!("file://{}", image.display())).await;
    h.put(fc_spec("m", 1, DesiredState::Running)).await;
    h.wait_machine("m", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    cases::all(&mut h.data, "m").await;
    // An agent from before ListExecs is refused at once, not left to hang; a newer one lists.
    match list_execs(&mut h.data, "m").await {
        Ok(_) => {}
        Err(e) => assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}"),
    }
    // And from before ConnectPort, a port connection is refused at once too.
    match common::port::connect(&mut h.data, "m", 1).await {
        Err(e) if e.kind() == ErrorKind::Unsupported => {}
        Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionRefused, "{e:?}"),
        Ok(_) => panic!("something listens on port 1"),
    }
    h.put(fc_spec("m", 2, DesiredState::Stopped)).await;
    h.wait_machine("m", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
}

/// Firecracker and gVisor machines from one Image on one node: their disks
/// are their own, stopping one leaves the other, and a towa-node restart
/// adopts what runs without starting it again.
#[tokio::test]
async fn both_classes_share_a_node_and_an_image() {
    if !enabled() || !gvisor_enabled() {
        return;
    }
    let mut h = Fc::new().await;
    let image = env("TOWA_FC_IMAGE");
    import(&mut h, "img", &format!("file://{}", image.display())).await;
    h.put(class_spec(FC_CLASS, "f", 1, DesiredState::Running))
        .await;
    h.put(class_spec(GV_CLASS, "g", 1, DesiredState::Running))
        .await;
    for id in ["f", "g"] {
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
        exec_on(&mut h, id, &["sh", "-c", &format!("echo {id} > /root/who")]).await;
    }
    // Each runs in its own class.
    let dmesg = exec_on(&mut h, "g", &["dmesg"]).await;
    assert!(dmesg.contains("gVisor"), "g is not in gVisor: {dmesg}");
    let dmesg = exec_on(&mut h, "f", &["dmesg"]).await;
    assert!(!dmesg.contains("gVisor"), "f is in gVisor");

    h.put(class_spec(FC_CLASS, "f", 2, DesiredState::Stopped))
        .await;
    h.wait_machine("f", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    assert_eq!(exec_on(&mut h, "g", &["cat", "/root/who"]).await, "g\n");

    let sentry = h.host.machine_pid(GV_CLASS);
    h.restart().await;
    h.wait_machine("g", "adopted", |m| m.phase() == Phase::Running)
        .await;
    h.wait_machine("f", "still stopped", |m| m.phase() == Phase::Stopped)
        .await;
    assert_eq!(h.host.machine_pid(GV_CLASS), sentry, "g was started again");

    h.put(class_spec(FC_CLASS, "f", 3, DesiredState::Running))
        .await;
    h.wait_machine("f", "running", |m| reconciled(m, 3, Phase::Running))
        .await;
    assert_eq!(exec_on(&mut h, "f", &["cat", "/root/who"]).await, "f\n");
    assert_eq!(exec_on(&mut h, "g", &["cat", "/root/who"]).await, "g\n");

    for id in ["f", "g"] {
        h.put(MachineSpec {
            id: id.into(),
            generation: 9,
            desired: DesiredState::Deleted as i32,
            ..Default::default()
        })
        .await;
    }
    for id in ["f", "g"] {
        h.wait_machine(id, "deleted", |m| m.phase() == Phase::Deleted)
            .await;
    }
    assert!(h.host.volumes().is_empty());
    h.host.assert_no_leftovers("after deleting both");
}

/// The pool's real use is read and reported, and new work is refused by it: with all of the
/// pool to be kept free, its own metadata is already too much.
#[tokio::test]
async fn the_pool_s_use_is_told_and_refuses_new_work() {
    if !enabled() {
        return;
    }
    let config = Config {
        min_free_percent: 100,
        ..fc_node_config()
    };
    let mut h = Fc::with_config(Host::new(), config).await;
    let s = h
        .wait_for("the storage's use", 20, |s| {
            s.node.as_ref().is_some_and(|n| n.storage.is_some())
        })
        .await;
    let told = s.node.unwrap().storage.unwrap();
    assert!(told.writable && !told.accepting, "{told:?}");
    assert!(told.data_used_percent < 5 && told.metadata_used_percent < 50);
    let source = format!("file://{}", env("TOWA_FC_IMAGE").display());
    h.client
        .start_operation(StartOperationRequest {
            id: "import".into(),
            spec: Some(import_op("img", &source)),
        })
        .await
        .unwrap();
    let s = h
        .wait_for("the import refused", 20, |s| {
            op(s, "import").is_some_and(|o| o.error.is_some())
        })
        .await;
    let e = op(&s, "import").unwrap().error.clone().unwrap();
    assert_eq!(e.kind(), ErrorKind::NoCapacity, "{e:?}");
    assert_eq!(h.host.used_blocks(), 0, "nothing was written");
}

/// Imports of the same content, by any image id, share one copy of its blocks and fetch it
/// once, also when they run at once and across a restart; each image still has a disk of its
/// own and is deleted alone. A source that cannot be named by its content is never shared.
#[tokio::test]
async fn imports_of_one_content_share_their_blocks() {
    if !enabled() {
        return;
    }
    let mut h = Fc::new().await;
    let image = env("TOWA_FC_IMAGE");
    let one = format!("file://{}#one-{}", image.display(), h.host.prefix);
    let tag_one = format!("one-{}", h.host.prefix);
    let a = import(&mut h, "a", &one).await;
    assert_eq!(fetches(&tag_one), 1);
    let before = h.host.used_blocks();
    let b = import(&mut h, "b", &one).await;
    assert_eq!(fetches(&tag_one), 1, "b was fetched again");
    assert_eq!(
        (&b.digest, b.size_bytes, &b.user),
        (&a.digest, a.size_bytes, &a.user)
    );
    let grew = h.host.used_blocks() - before;
    assert!(grew < 16, "b took {grew} blocks of its own");

    // At once: the second waits for the first, and snapshots it.
    let two = format!("file://{}#two-{}", image.display(), h.host.prefix);
    for id in ["c", "d"] {
        h.client
            .start_operation(StartOperationRequest {
                id: format!("import-{id}"),
                spec: Some(import_op(id, &two)),
            })
            .await
            .unwrap();
    }
    for id in ["c", "d"] {
        import(&mut h, id, &two).await;
    }
    assert_eq!(fetches(&format!("two-{}", h.host.prefix)), 1);

    // A plain file can change under its name: fetched each time.
    let plain = h.host.dir.join("plain.ext4");
    std::os::unix::fs::symlink(&image, &plain).unwrap();
    let plain_ref = format!("file://{}", plain.display());
    import(&mut h, "p", &plain_ref).await;
    import(&mut h, "q", &plain_ref).await;
    assert_eq!(fetches(&plain.display().to_string()), 2);

    // A disk of each image's own.
    for (m, img) in [("ma", "a"), ("mb", "b")] {
        h.put(MachineSpec {
            image_id: img.into(),
            ..fc_spec(m, 1, DesiredState::Running)
        })
        .await;
        h.wait_machine(m, "running", |s| reconciled(s, 1, Phase::Running))
            .await;
    }
    exec_on(&mut h, "ma", &["sh", "-c", "echo a > /root/mark && sync"]).await;
    assert_eq!(
        exec_on(
            &mut h,
            "mb",
            &["sh", "-c", "cat /root/mark 2>/dev/null || echo none"]
        )
        .await,
        "none\n"
    );

    // a goes alone; b and its machine stay.
    h.put(MachineSpec {
        id: "ma".into(),
        generation: 9,
        desired: DesiredState::Deleted as i32,
        ..Default::default()
    })
    .await;
    h.wait_machine("ma", "deleted", |m| m.phase() == Phase::Deleted)
        .await;
    h.client
        .start_operation(StartOperationRequest {
            id: "delete-a".into(),
            spec: Some(delete_op("a")),
        })
        .await
        .unwrap();
    h.wait_for("a deleted", 60, |s| {
        !s.images.iter().any(|i| i.id == "a")
            && op(s, "delete-a").is_some_and(|o| o.finished_at.is_some())
    })
    .await;
    // Read from the disk, not the page cache.
    assert_eq!(
        exec_on(
            &mut h,
            "mb",
            &[
                "sh",
                "-c",
                "echo 3 > /proc/sys/vm/drop_caches && cat /etc/os-release > /dev/null && echo ok"
            ]
        )
        .await,
        "ok\n"
    );

    // Across a restart, from b now that a is gone; the new image boots.
    h.restart().await;
    let e = import(&mut h, "e", &one).await;
    assert_eq!(fetches(&tag_one), 1, "e was fetched again");
    assert_eq!(e.digest, a.digest);
    h.put(MachineSpec {
        image_id: "e".into(),
        ..fc_spec("me", 1, DesiredState::Running)
    })
    .await;
    h.wait_machine("me", "running", |s| reconciled(s, 1, Phase::Running))
        .await;
    assert_eq!(
        exec_on(
            &mut h,
            "me",
            &["sh", "-c", "cat /root/mark 2>/dev/null || echo none"]
        )
        .await,
        "none\n"
    );

    for m in ["mb", "me"] {
        h.put(MachineSpec {
            id: m.into(),
            generation: 9,
            desired: DesiredState::Deleted as i32,
            ..Default::default()
        })
        .await;
    }
    for m in ["mb", "me"] {
        h.wait_machine(m, "deleted", |s| s.phase() == Phase::Deleted)
            .await;
    }
    assert!(h.host.volumes().is_empty());
    h.host.assert_no_leftovers("after deleting the machines");
}

/// The sandbox can write where its agent's socket is. A link put there in
/// the socket's place must not lead towa-node to a socket of the host.
#[tokio::test]
async fn a_sandbox_cannot_redirect_its_agent_socket() {
    if !enabled() || !gvisor_enabled() {
        return;
    }
    let mut h = Fc::new().await;
    let image = env("TOWA_FC_IMAGE");
    import(&mut h, "img", &format!("file://{}", image.display())).await;
    h.put(class_spec(GV_CLASS, "m", 1, DesiredState::Running))
        .await;
    h.wait_machine("m", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    // The socket's directory takes no more than a few files: the sandbox
    // cannot fill the host's disk through it.
    let r = exec_on(
        &mut h,
        "m",
        &["sh", "-c", "dd if=/dev/zero of=/run/towa/io/x bs=1M count=64 2>/dev/null; echo $?; rm -f /run/towa/io/x"],
    )
    .await;
    assert_ne!(r.trim(), "0", "64 MiB fit in the socket's directory");
    // A socket of the host that counts who connects to it.
    let bait = h.host.dir.join("bait.sock");
    let listener = tokio::net::UnixListener::bind(&bait).unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    let accepting = tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    exec_out(
        &mut h,
        &[
            "sh",
            "-c",
            &format!(
                "rm -f /run/towa/io/agent.sock && ln -s {} /run/towa/io/agent.sock",
                bait.display()
            ),
        ],
    )
    .await;
    // New connections go nowhere now; stopping still works, within its
    // deadline, without reaching the bait.
    let e = open(&mut h.data, start("m", &["true"]))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::GuestUnreachable);
    let t0 = std::time::Instant::now();
    h.put(class_spec(GV_CLASS, "m", 2, DesiredState::Stopped))
        .await;
    h.wait_machine("m", "stopped", |m| reconciled(m, 2, Phase::Stopped))
        .await;
    assert!(t0.elapsed() < Duration::from_secs(30));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "towa-node followed the link"
    );
    accepting.abort();
}

/// The step that fails now and then (2 GiB written and synced from a 512
/// MiB VM), again and again in one boot, to find out why. Run with
/// TOWA_FC_REPEAT=<times>.
#[tokio::test]
async fn large_writes_repeat() {
    let Ok(times) = std::env::var("TOWA_FC_REPEAT").map(|n| n.parse::<usize>().unwrap()) else {
        eprintln!("skipped: TOWA_FC_REPEAT is not set");
        return;
    };
    if !enabled() {
        return;
    }
    let mut h = Fc::new().await;
    let image = env("TOWA_FC_IMAGE");
    import(&mut h, "img", &format!("file://{}", image.display())).await;
    h.put(class_spec(FC_CLASS, "m", 1, DesiredState::Running))
        .await;
    h.wait_machine("m", "running", |m| reconciled(m, 1, Phase::Running))
        .await;
    let mut worst = Duration::ZERO;
    for i in 0..times {
        let t = std::time::Instant::now();
        let mut s = open(
            &mut h.data,
            start(
                "m",
                &[
                    "sh",
                    "-c",
                    "dd if=/dev/zero of=/root/big bs=1M count=2048 status=progress && (while sleep 1; do echo syncing >&2; done & sync; kill $!) && rm /root/big",
                ],
            ),
        )
        .await
        .unwrap();
        s.started().await;
        // The output comes about every second; the longest silence is how
        // long the guest could not be heard.
        let mut last = std::time::Instant::now();
        let mut round_worst = Duration::ZERO;
        loop {
            let m = tokio::time::timeout(Duration::from_secs(120), s.rx.message())
                .await
                .expect("silent for two minutes")
                .unwrap();
            round_worst = round_worst.max(last.elapsed());
            last = std::time::Instant::now();
            match m.and_then(|m| m.msg) {
                Some(towa_node_proto::v1::exec_response::Msg::Exit(_)) | None => break,
                _ => {}
            }
        }
        worst = worst.max(round_worst);
        eprintln!(
            "round {i}: {:?}, longest silence {round_worst:?}",
            t.elapsed()
        );
    }
    eprintln!("the longest silence: {worst:?}");
    let console = h.host.console();
    assert!(
        !console.contains("starting it again"),
        "the agent restarted: {console}"
    );
}

/// kanata, run as the service of its own it is in production, for one test; and the host's
/// rules for the machines' links, removed with it.
struct KanataService {
    child: std::process::Child,
    dir: PathBuf,
    settings: PathBuf,
    table: String,
}

impl KanataService {
    /// The secret the guests must never see.
    const SECRET: &'static str = "real-secret-4242";

    fn start(host: &Host, upstream: std::net::SocketAddr) -> Self {
        let dir = host.dir.join("kanata");
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("kanata.toml");
        std::fs::write(
            &settings,
            format!(
                r#"state_dir = "{d}/state"
mode = "managed"
internal_host = "proxy.internal"
[listen]
http = ["0.0.0.0:{base}0"]
https = ["0.0.0.0:{base}1"]
transparent = ["0.0.0.0:{base}2"]
interception = "redirect"
[admin]
socket = "{d}/admin.sock"
[dns]
mode = "fake-ip"
listen = ["0.0.0.0:{base}3"]
[private]
allow = ["127.0.0.0/8"]
own = ["10.77.0.0/16"]
[upstream]
connect_to = ["echo.test:80={upstream}"]
[secrets]
env_refs = ["KANATA_SECRET_"]
[log]
file = "{d}/requests.jsonl"
"#,
                d = dir.display(),
                base = Self::port_base(),
            ),
        )
        .unwrap();
        let log = std::fs::File::create(dir.join("kanata.log")).unwrap();
        let child = Command::new(env("TOWA_KANATA_BIN"))
            .args(["run", "-s"])
            .arg(&settings)
            .env("KANATA_SECRET_TOKEN", Self::SECRET)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let k = KanataService {
            child,
            dir,
            settings,
            table: format!("{}-egress", host.prefix),
        };
        for _ in 0..100 {
            if k.socket().exists() {
                return k;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("kanata did not start: {}", k.log());
    }

    /// kanata's listeners at <base>0..<base>3, apart for each run.
    fn port_base() -> u32 {
        1900 + std::process::id() % 100
    }

    fn ports() -> Vec<u16> {
        (0..4)
            .map(|i| (Self::port_base() * 10 + i) as u16)
            .collect()
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("admin.sock")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("kanata.log")).unwrap_or_default()
    }

    async fn config(&self, db: &Path) -> Config {
        let prefix = format!("e{}", std::process::id() % 100_000);
        let tables = towa_node::runtime::net::load_host_rules(
            &env("TOWA_KANATA_BIN"),
            &self.settings,
            &prefix,
            &Self::ports(),
            &self.table,
        )
        .await
        .unwrap();
        let kanata: Arc<dyn towa_node::egress::Kanata> =
            Arc::new(towa_node::egress::HttpKanata::new(self.socket()));
        let egress = towa_node::egress::Egress::open(kanata, Store::open(db).unwrap()).unwrap();
        Config {
            egress: Some(towa_node::node::EgressSettings {
                egress,
                link_prefix: prefix,
                ca_pem: std::fs::read(self.dir.join("state/ca.pem")).unwrap(),
                internal_host: "proxy.internal".into(),
                tables,
            }),
            ..fc_node_config()
        }
    }
}

impl Drop for KanataService {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = Command::new("nft")
            .args(["delete", "table", "inet", &self.table])
            .status();
        let _ = Command::new("nft")
            .args(["delete", "table", "inet", "kanata"])
            .status();
    }
}

/// An upstream on the host's loopback that answers each request with the request's head, as
/// it arrived.
async fn echo_upstream() -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    head.len()
                );
                let _ = s.write_all(reply.as_bytes()).await;
                let _ = s.write_all(&head).await;
            });
        }
    });
    addr
}

fn egress_config(
    version: u64,
    machines: &[&str],
    with_secret: bool,
) -> towa_node_proto::v1::EgressConfig {
    use towa_node_proto::v1::MachineEgress;
    towa_node_proto::v1::EgressConfig {
        version,
        shared_json: serde_json::json!({
            "secret_sources": {"env": {"type": "env"}},
            "secrets": {"tok": {"source": "env", "ref": "KANATA_SECRET_TOKEN"}},
            "rulesets": {"web": {
                "slots": {"token": {"placeholder": "tok_{id}", "hints": {"env": ["TOKEN"]}}},
                "allow": [{"hosts": ["echo.test"], "allow_private": true}],
                // Plain HTTP to the echo upstream: inject rules default to 443 over TLS.
                "inject": [{"slot": "token", "hosts": ["echo.test"], "ports": [80],
                            "plaintext": true, "header": "authorization"}],
            }},
            "profiles": {"web": {"rulesets": ["web"]}},
        })
        .to_string(),
        machines: machines
            .iter()
            .map(|id| {
                let mut m = MachineEgress {
                    profile: "web".into(),
                    ..Default::default()
                };
                if with_secret {
                    m.secrets.insert("web.token".into(), "tok".into());
                }
                (id.to_string(), m)
            })
            .collect(),
    }
}

async fn put_egress(h: &mut Fc, c: towa_node_proto::v1::EgressConfig) {
    let version = c.version;
    h.client
        .put_egress(towa_node_proto::v1::PutEgressRequest { config: Some(c) })
        .await
        .unwrap();
    h.wait_for("the egress configuration applied", 30, |s| {
        s.node
            .as_ref()
            .and_then(|n| n.egress.as_ref())
            .is_some_and(|e| e.applied_version >= version)
    })
    .await;
}

/// Runs `script` in the machine with sh and returns its standard output (exit status ignored).
async fn sh_on(h: &mut Fc, id: &str, script: &str) -> String {
    exec_on(h, id, &["sh", "-c", &format!("{script}; true")]).await
}

/// Stage 1e on a real host: machines of both classes go out only through kanata, which kanata
/// takes as theirs; what it refuses is read back as denials; the placeholder in the guest
/// becomes the real value only on the way out; and once the assignment is gone, it is not
/// replaced any more.
#[tokio::test]
async fn machines_go_out_only_through_kanata() {
    if !enabled() || std::env::var("TOWA_KANATA_BIN").is_err() {
        eprintln!("skipped: TOWA_KANATA_BIN is not set");
        return;
    }
    let Ok(caps) = std::env::var("TOWA_FC_REGISTRY_IMAGE") else {
        eprintln!("skipped: TOWA_FC_REGISTRY_IMAGE is not set");
        return;
    };
    let net_image = caps.replace("/caps:", "/net:");
    let host = Host::new();
    let upstream = echo_upstream().await;
    let kanata = KanataService::start(&host, upstream);
    let db = host.dir.join("state.db");
    let config = kanata.config(&db).await;
    let mut h = Fc::with_config(host, config).await;
    import(&mut h, "net", &net_image).await;

    let mut classes = vec![FC_CLASS];
    if gvisor_enabled() {
        classes.push(GV_CLASS);
    }
    let ids: Vec<String> = classes.iter().map(|c| format!("e-{c}")).collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    put_egress(&mut h, egress_config(1, &id_refs, true)).await;
    for (class, id) in classes.iter().zip(&ids) {
        let mut s = class_spec(class, id, 1, DesiredState::Running);
        s.image_id = "net".into();
        s.network = Some(NetworkSpec {
            mode: EgressMode::Managed as i32,
        });
        h.put(s).await;
    }
    for id in &ids {
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
    }

    for id in &ids {
        eprintln!("--- {id}");
        // kanata's CA is trusted, and kanata takes the traffic as the machine's.
        let who = sh_on(
            &mut h,
            id,
            "curl -sS -m 10 https://proxy.internal/v1/whoami 2>&1",
        )
        .await;
        assert!(
            who.contains(id.as_str()),
            "{id}: whoami: {who}\n{}",
            kanata.log()
        );
        // The guest holds a placeholder; the upstream gets the real value.
        let token = sh_on(&mut h, id, "printenv TOKEN").await;
        assert!(token.trim().starts_with("tok_"), "{id}: TOKEN={token}");
        assert!(!token.contains(KanataService::SECRET));
        let seen = sh_on(
            &mut h,
            id,
            "curl -sS -m 10 -H \"authorization: Bearer $TOKEN\" http://echo.test/ 2>&1",
        )
        .await;
        assert!(
            seen.contains(&format!("Bearer {}", KanataService::SECRET)),
            "{id}: the upstream saw: {seen}\n{}",
            kanata.log()
        );
        let env_all = sh_on(
            &mut h,
            id,
            "cat /proc/1/environ /proc/self/environ | tr '\\0' '\\n'",
        )
        .await;
        assert!(
            !env_all.contains(KanataService::SECRET),
            "{id}: the secret is in the guest"
        );
        // What the rules do not allow is refused, and an address bypasses nothing.
        let code = sh_on(
            &mut h,
            id,
            "curl -s -o /dev/null -w '%{http_code}' -m 10 http://blocked.test/",
        )
        .await;
        assert_eq!(code.trim(), "403", "{id}: blocked.test answered {code}");
        let direct = sh_on(
            &mut h,
            id,
            "curl -s -o /dev/null -w '%{http_code}' -m 10 http://1.1.1.1/",
        )
        .await;
        assert_ne!(direct.trim(), "200", "{id}: reached 1.1.1.1 directly");
    }
    // The refusals, read back by cursor.
    let page = h
        .client
        .read_denials(towa_node_proto::v1::ReadDenialsRequest {
            after: 0,
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    for id in &ids {
        assert!(
            page.records
                .iter()
                .any(|r| r.client == *id && r.record_json.contains("blocked.test")),
            "{id}: no denial for blocked.test: {page:#?}"
        );
    }

    // The assignment taken away: the placeholder goes out as it is.
    put_egress(&mut h, egress_config(2, &id_refs, false)).await;
    for id in &ids {
        let seen = sh_on(
            &mut h,
            id,
            "curl -sS -m 10 -H \"authorization: Bearer $TOKEN\" http://echo.test/ 2>&1",
        )
        .await;
        assert!(
            !seen.contains(KanataService::SECRET),
            "{id}: still replaced after the assignment went: {seen}"
        );
    }

    // A towa-node restart: the guests are configured and checked again, and still go out.
    h.restart().await;
    for id in &ids {
        h.wait_machine(id, "running after the restart", |m| {
            reconciled(m, 1, Phase::Running)
        })
        .await;
        let who = sh_on(
            &mut h,
            id,
            "curl -sS -m 10 https://proxy.internal/v1/whoami 2>&1",
        )
        .await;
        assert!(
            who.contains(id.as_str()),
            "{id}: whoami after the restart: {who}"
        );
    }

    for (class, id) in classes.iter().zip(&ids) {
        let mut s = class_spec(class, id, 2, DesiredState::Deleted);
        s.image_id = "net".into();
        s.network = Some(NetworkSpec {
            mode: EgressMode::Managed as i32,
        });
        h.put(s).await;
    }
    for id in &ids {
        h.wait_machine(id, "deleted", |m| m.phase() == Phase::Deleted)
            .await;
    }
    let netns = sh("ip netns list");
    assert!(!netns.contains(&h.host.prefix), "netns left: {netns}");
    drop(kanata);
}

/// Stage 1f's completion on a real host, both classes: across a suspend and a restore, with a
/// towa-node restart while suspended, tmux and a development server keep running with the same
/// pids, a process started before keeps going out with the same placeholder (and the upstream
/// still gets the real value), a PTY session is attached again, memory written before is the
/// same, and a Firecracker guest's clock is right. A second round restores from a diff.
#[tokio::test]
async fn machines_come_back_from_suspend_as_they_ran() {
    if !enabled() || std::env::var("TOWA_KANATA_BIN").is_err() {
        eprintln!("skipped: TOWA_KANATA_BIN is not set");
        return;
    }
    let Ok(caps) = std::env::var("TOWA_FC_REGISTRY_IMAGE") else {
        eprintln!("skipped: TOWA_FC_REGISTRY_IMAGE is not set");
        return;
    };
    let net_image = caps.replace("/caps:", "/net:");
    let host = Host::new();
    let upstream = echo_upstream().await;
    let kanata = KanataService::start(&host, upstream);
    let db = host.dir.join("state.db");
    let config = kanata.config(&db).await;
    let mut h = Fc::with_config(host, config).await;
    import(&mut h, "net", &net_image).await;

    let mut classes = vec![FC_CLASS];
    if gvisor_enabled() {
        classes.push(GV_CLASS);
    }
    let ids: Vec<String> = classes.iter().map(|c| format!("s-{c}")).collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    put_egress(&mut h, egress_config(1, &id_refs, true)).await;
    let spec_of = |class: &str, id: &str, generation: u64, desired: DesiredState| {
        let mut s = class_spec(class, id, generation, desired);
        s.image_id = "net".into();
        s.network = Some(NetworkSpec {
            mode: EgressMode::Managed as i32,
        });
        s
    };
    for (class, id) in classes.iter().zip(&ids) {
        h.put(spec_of(class, id, 1, DesiredState::Running)).await;
    }
    for id in &ids {
        h.wait_machine(id, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
    }

    // What should live on, in each machine.
    struct Before {
        pids: String,
        blob: String,
        token: String,
        tty: String,
        tty_offset: u64,
    }
    let mut before = vec![];
    for id in &ids {
        sh_on(
            &mut h,
            id,
            "tmux new-session -d -s dev 'python3 -m http.server 8000'; \
             setsid -f sh -c 'echo $$ > /tmp/loop.pid; while true; do curl -sS -m 5 -H \"authorization: Bearer $TOKEN\" \
               http://echo.test/ > /tmp/seen.new 2>&1 && mv /tmp/seen.new /tmp/seen; sleep 1; done' \
               </dev/null >/dev/null 2>&1; \
             mkdir -p /mnt/t && mount -t tmpfs -o size=128m tmpfs /mnt/t && \
             head -c 32M /dev/urandom > /mnt/t/a",
        )
        .await;
        let mut pids = String::new();
        for _ in 0..50 {
            // tmux's server, the development server in its pane, the loop.
            pids = sh_on(
                &mut h,
                id,
                "echo $(tmux display -p -t dev '#{pid}') $(tmux list-panes -t dev -F '#{pane_pid}') $(cat /tmp/loop.pid)",
            )
            .await
            .trim()
            .to_owned();
            if pids.split_whitespace().count() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(pids.split_whitespace().count() >= 3, "{id}: pids {pids}");
        let blob = sh_on(&mut h, id, "sha256sum /mnt/t/a").await;
        let token = sh_on(&mut h, id, "printenv TOKEN").await.trim().to_owned();
        assert!(token.starts_with("tok_"), "{id}: TOKEN={token}");
        // A PTY session, left with some output.
        let mut s = open(&mut h.data, start_tty(id, &["sh"], 24, 80))
            .await
            .unwrap();
        let tty = s.started().await;
        s.stdin("echo before-$((40+2))\n").await;
        let r = s
            .read_until(|r| Read::text(&r.stdout).contains("before-42"))
            .await;
        let tty_offset = r
            .stdout
            .iter()
            .map(|(o, d)| o + d.len() as u64)
            .max()
            .unwrap();
        drop(s);
        before.push(Before {
            pids,
            blob,
            token,
            tty,
            tty_offset,
        });
    }

    let mut before_b_hashes: Vec<String> = vec![];
    let mut generation = 1;
    for round in 1..=2 {
        eprintln!("--- round {round}");
        generation += 1;
        for (class, id) in classes.iter().zip(&ids) {
            h.put(spec_of(class, id, generation, DesiredState::Suspended))
                .await;
        }
        let g = generation;
        for id in &ids {
            h.wait_machine(id, "suspended", |m| reconciled(m, g, Phase::Suspended))
                .await;
        }
        assert!(
            h.host.machine_pid(FC_CLASS).is_empty(),
            "a suspended VM still runs"
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
        if round == 1 {
            // towa-node restarted while they are suspended.
            h.restart().await;
            for id in &ids {
                h.wait_machine(id, "suspended after the restart", |m| {
                    reconciled(m, g, Phase::Suspended)
                })
                .await;
            }
        }
        generation += 1;
        for (class, id) in classes.iter().zip(&ids) {
            h.put(spec_of(class, id, generation, DesiredState::Running))
                .await;
        }
        let g = generation;
        for id in &ids {
            h.wait_machine(id, "restored", |m| {
                reconciled(m, g, Phase::Running)
                    && m.last_restore.as_ref().is_some_and(|r| !r.cold_boot)
            })
            .await;
        }
        for (i, id) in ids.iter().enumerate() {
            let b = &before[i];
            let alive = sh_on(
                &mut h,
                id,
                &format!("for p in {}; do kill -0 $p && echo alive; done", b.pids),
            )
            .await;
            assert_eq!(
                alive.lines().count(),
                b.pids.split_whitespace().count(),
                "{id}: processes went: {} -> {alive}",
                b.pids
            );
            let tmux = sh_on(&mut h, id, "tmux has-session -t dev && echo yes").await;
            assert_eq!(tmux.trim(), "yes", "{id}: the tmux session went");
            let code = sh_on(
                &mut h,
                id,
                "curl -s -o /dev/null -w '%{http_code}' -m 5 http://127.0.0.1:8000/",
            )
            .await;
            assert_eq!(code.trim(), "200", "{id}: the development server");
            assert_eq!(
                sh_on(&mut h, id, "sha256sum /mnt/t/a").await,
                b.blob,
                "{id}"
            );
            if round == 2 {
                assert_eq!(
                    sh_on(&mut h, id, "sha256sum /mnt/t/b").await,
                    before_b_hashes[i],
                    "{id}"
                );
            }
            // The clock.
            let guest: i64 = sh_on(&mut h, id, "date +%s").await.trim().parse().unwrap();
            let host_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            assert!(
                (guest - host_now).abs() <= 2,
                "{id}: the clock is {}s off",
                guest - host_now
            );
            // The process from before goes out with its placeholder, replaced on the way.
            sh_on(&mut h, id, "rm -f /tmp/seen").await;
            let mut seen = String::new();
            for _ in 0..50 {
                seen = sh_on(&mut h, id, "cat /tmp/seen 2>/dev/null").await;
                if !seen.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            assert!(
                seen.contains(&format!("Bearer {}", KanataService::SECRET)),
                "{id}: after the restore the upstream saw: {seen}\n{}",
                kanata.log()
            );
            assert_eq!(
                sh_on(&mut h, id, "printenv TOKEN").await.trim(),
                b.token,
                "{id}: the placeholder changed"
            );
            // The PTY session, attached again from where it was left.
            let mut s = open(&mut h.data, attach_tty(id, &b.tty, b.tty_offset, 24, 80))
                .await
                .unwrap();
            s.stdin(&format!("echo after-{round}-$((40+2))\n")).await;
            s.read_until(|r| Read::text(&r.stdout).contains(&format!("after-{round}-42")))
                .await;
        }
        if round == 1 {
            // Memory written after the first restore, for the diff of the second.
            for id in &ids {
                sh_on(&mut h, id, "head -c 16M /dev/urandom > /mnt/t/b").await;
                before_b_hashes.push(sh_on(&mut h, id, "sha256sum /mnt/t/b").await);
            }
        }
    }

    for (class, id) in classes.iter().zip(&ids) {
        generation += 1;
        h.put(spec_of(class, id, generation, DesiredState::Deleted))
            .await;
    }
    for id in &ids {
        h.wait_machine(id, "deleted", |m| m.phase() == Phase::Deleted)
            .await;
    }
    let left: Vec<_> = std::fs::read_dir(h.host.dir.join("jail/suspended"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "images left: {left:?}");
    drop(kanata);
}

/// Stage 1g's completion on a real host: an image committed from a stopped machine of each
/// class gives machines that have the disk, but their own machine-id, SSH host keys and egress
/// identity (kanata takes them as themselves, with placeholders of their own; the original's
/// placeholder, written on the disk, is not replaced for them). Their identity stays across
/// their own stop and start; a Firecracker child grows its filesystem to its bigger disk; an
/// image a Firecracker guest wrote is refused by gVisor, and one from gVisor runs on both.
#[tokio::test]
async fn machines_from_a_commit_are_machines_of_their_own() {
    if !enabled() || std::env::var("TOWA_KANATA_BIN").is_err() {
        eprintln!("skipped: TOWA_KANATA_BIN is not set");
        return;
    }
    let Ok(caps) = std::env::var("TOWA_FC_REGISTRY_IMAGE") else {
        eprintln!("skipped: TOWA_FC_REGISTRY_IMAGE is not set");
        return;
    };
    let net_image = caps.replace("/caps:", "/net:");
    let host = Host::new();
    let upstream = echo_upstream().await;
    let kanata = KanataService::start(&host, upstream);
    let db = host.dir.join("state.db");
    let config = kanata.config(&db).await;
    let mut h = Fc::with_config(host, config).await;
    import(&mut h, "net", &net_image).await;

    let mut classes = vec![FC_CLASS];
    if gvisor_enabled() {
        classes.push(GV_CLASS);
    }
    // Sources, their children of the same class, and (with gVisor) a Firecracker child of the
    // gVisor image.
    let mut all: Vec<String> = vec![];
    for c in &classes {
        all.push(format!("src-{c}"));
        all.push(format!("child-{c}"));
    }
    if gvisor_enabled() {
        all.push("cross-fc".into());
    }
    let refs: Vec<&str> = all.iter().map(String::as_str).collect();
    put_egress(&mut h, egress_config(1, &refs, true)).await;
    let spec_of = |class: &str, id: &str, image: &str, generation: u64, desired: DesiredState| {
        let mut s = class_spec(class, id, generation, desired);
        s.image_id = image.into();
        s.network = Some(NetworkSpec {
            mode: EgressMode::Managed as i32,
        });
        s
    };
    // Children have a bigger disk than the source's: the filesystem grows to it.
    let child_spec =
        |class: &str, id: &str, image: &str, generation: u64, desired: DesiredState| {
            let mut s = spec_of(class, id, image, generation, desired);
            s.resources.as_mut().unwrap().disk_bytes = 6144 * MIB;
            s
        };
    let commit = |image: &str, machine: &str, generation: u64| StartOperationRequest {
        id: format!("commit-{image}"),
        spec: Some(OperationSpec {
            kind: Some(operation_spec::Kind::CommitImage(
                towa_node_proto::v1::CommitImage {
                    image_id: image.into(),
                    machine_id: machine.into(),
                    generation,
                    user: String::new(),
                },
            )),
        }),
    };

    struct Source {
        machine_id: String,
        token: String,
    }
    let mut sources = vec![];
    for c in &classes {
        let src = format!("src-{c}");
        h.put(spec_of(c, &src, "net", 1, DesiredState::Running))
            .await;
        h.wait_machine(&src, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
        // What the machine leaves on its disk: a machine-id, a host key, its placeholder in a
        // file of the tenant's own, and a file to find again.
        sh_on(
            &mut h,
            &src,
            "[ -s /etc/machine-id ] || echo 0123456789abcdef0123456789abcdef > /etc/machine-id; \
             mkdir -p /etc/ssh && echo old-key > /etc/ssh/ssh_host_test_key; \
             printenv TOKEN > /root/token; echo kept > /root/made-in-src; sync",
        )
        .await;
        let machine_id = sh_on(&mut h, &src, "cat /etc/machine-id")
            .await
            .trim()
            .to_owned();
        let token = sh_on(&mut h, &src, "printenv TOKEN")
            .await
            .trim()
            .to_owned();
        assert!(token.starts_with("tok_"), "{src}: TOKEN={token}");
        // The disk ran as this machine: a towa-node restart and a stop and start change none
        // of it (only another machine's first boot does).
        h.put(spec_of(c, &src, "net", 2, DesiredState::Stopped))
            .await;
        h.wait_machine(&src, "stopped", |m| reconciled(m, 2, Phase::Stopped))
            .await;
        h.put(spec_of(c, &src, "net", 3, DesiredState::Running))
            .await;
        h.wait_machine(&src, "running again", |m| reconciled(m, 3, Phase::Running))
            .await;
        assert_eq!(
            sh_on(&mut h, &src, "cat /etc/machine-id").await.trim(),
            machine_id,
            "{src}: its own machine-id changed"
        );
        h.put(spec_of(c, &src, "net", 4, DesiredState::Stopped))
            .await;
        h.wait_machine(&src, "stopped", |m| reconciled(m, 4, Phase::Stopped))
            .await;

        let image = format!("img-{c}");
        h.client
            .start_operation(commit(&image, &src, 4))
            .await
            .unwrap();
        let s = h
            .wait_for("the commit", 120, |s| {
                s.images
                    .iter()
                    .any(|i| i.id == image && i.state() == ImageState::Ready)
                    || op(s, &format!("commit-{image}")).is_some_and(|o| o.error.is_some())
            })
            .await;
        if let Some(e) = op(&s, &format!("commit-{image}")).and_then(|o| o.error.clone()) {
            panic!("committing {src}: {e:?}");
        }
        let img = s.images.iter().find(|i| i.id == image).unwrap();
        assert_eq!(img.guest_written, *c == FC_CLASS, "{image}: {img:?}");
        sources.push(Source { machine_id, token });
    }

    let check_child = |class: &'static str, child: String, src: usize| (class, child, src);
    let mut children = vec![];
    for (i, c) in classes.iter().enumerate() {
        children.push(check_child(c, format!("child-{c}"), i));
    }
    if gvisor_enabled() {
        // gVisor's image on Firecracker.
        children.push(check_child(FC_CLASS, "cross-fc".into(), 1));
    }
    for (class, child, src) in &children {
        let image = format!("img-{}", classes[*src]);
        h.put(child_spec(class, child, &image, 1, DesiredState::Running))
            .await;
        h.wait_machine(child, "running", |m| reconciled(m, 1, Phase::Running))
            .await;
        eprintln!("--- {child} from {image}");
        let source = &sources[*src];
        assert_eq!(
            sh_on(&mut h, child, "cat /root/made-in-src").await.trim(),
            "kept"
        );
        let machine_id = sh_on(&mut h, child, "cat /etc/machine-id")
            .await
            .trim()
            .to_owned();
        assert_eq!(machine_id.len(), 32, "{child}: machine-id {machine_id}");
        assert_ne!(
            machine_id, source.machine_id,
            "{child}: the source's machine-id"
        );
        let keys = sh_on(
            &mut h,
            child,
            "cat /etc/ssh/ssh_host_test_key 2>&1; ls /etc/ssh",
        )
        .await;
        assert!(
            !keys.contains("old-key"),
            "{child}: the source's host key: {keys}"
        );
        assert!(
            keys.contains("ssh_host_ed25519_key"),
            "{child}: no new host keys: {keys}"
        );
        let record = sh_on(&mut h, child, "cat /var/lib/towa/machine-id").await;
        assert_eq!(record.trim(), child.as_str());
        // kanata takes it as itself, with a placeholder of its own.
        let who = sh_on(
            &mut h,
            child,
            "curl -sS -m 10 https://proxy.internal/v1/whoami 2>&1",
        )
        .await;
        assert!(who.contains(child.as_str()), "{child}: whoami: {who}");
        let token = sh_on(&mut h, child, "printenv TOKEN")
            .await
            .trim()
            .to_owned();
        assert!(token.starts_with("tok_"), "{child}: TOKEN={token}");
        assert_ne!(token, source.token, "{child}: the source's placeholder");
        let in_run = sh_on(
            &mut h,
            child,
            &format!("grep -rl '{}' /run 2>/dev/null", source.token),
        )
        .await;
        assert!(
            in_run.trim().is_empty(),
            "{child}: the source's placeholder under /run: {in_run}"
        );
        let seen = sh_on(
            &mut h,
            child,
            "curl -sS -m 10 -H \"authorization: Bearer $TOKEN\" http://echo.test/ 2>&1",
        )
        .await;
        assert!(
            seen.contains(&format!("Bearer {}", KanataService::SECRET)),
            "{child}: {seen}"
        );
        // The source's placeholder, from the file it left: not replaced for this machine.
        let seen = sh_on(
            &mut h,
            child,
            "curl -sS -m 10 -H \"authorization: Bearer $(cat /root/token)\" http://echo.test/ 2>&1",
        )
        .await;
        assert!(
            !seen.contains(KanataService::SECRET),
            "{child}: the source's placeholder was replaced: {seen}"
        );
        // The filesystem fills the disk (more than the source's 4 GiB).
        let kb: u64 = sh_on(&mut h, child, "df -k --output=size / | tail -1")
            .await
            .trim()
            .parse()
            .unwrap();
        assert!(
            kb > 5 * 1024 * 1024,
            "{child}: the root filesystem is {kb} KiB"
        );
        // Its identity stays across its own stop and start.
        h.put(child_spec(class, child, &image, 2, DesiredState::Stopped))
            .await;
        h.wait_machine(child, "stopped", |m| reconciled(m, 2, Phase::Stopped))
            .await;
        h.put(child_spec(class, child, &image, 3, DesiredState::Running))
            .await;
        h.wait_machine(child, "running again", |m| reconciled(m, 3, Phase::Running))
            .await;
        assert_eq!(
            sh_on(&mut h, child, "cat /etc/machine-id").await.trim(),
            machine_id,
            "{child}: its machine-id changed at its own boot"
        );
    }

    if gvisor_enabled() {
        // The image a Firecracker guest wrote, on gVisor: refused.
        let r = h
            .client
            .put_machine(PutMachineRequest {
                spec: Some(spec_of(
                    GV_CLASS,
                    "cross-gv",
                    "img-firecracker",
                    1,
                    DesiredState::Running,
                )),
            })
            .await;
        let e = ErrorDetail::from_status(&r.unwrap_err()).unwrap();
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{e:?}");
    }

    let mut generation = 10;
    for (class, child, src) in &children {
        generation += 1;
        let image = format!("img-{}", classes[*src]);
        h.put(child_spec(
            class,
            child,
            &image,
            generation,
            DesiredState::Deleted,
        ))
        .await;
    }
    for c in &classes {
        generation += 1;
        h.put(spec_of(
            c,
            &format!("src-{c}"),
            "net",
            generation,
            DesiredState::Deleted,
        ))
        .await;
    }
    for id in &all {
        h.wait_machine(id, "deleted", |m| m.phase() == Phase::Deleted)
            .await;
    }
    drop(kanata);
}
