//! towa: the minimal CLI. It only calls the API; answers are printed as
//! JSON.
//!
//! TOWA_URL and TOWA_TOKEN (or --url and --token) say where and as whom.
//! exec, shell, attach and file get a token from towa-api, then talk to the
//! machine's node directly.

mod data;

use std::io::{BufRead, BufReader};

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use towa_node_proto::data_token::Op;

#[derive(Parser)]
#[command(name = "towa", about = "The towa API from the command line")]
struct Cli {
    #[arg(long, env = "TOWA_URL", default_value = "http://127.0.0.1:7400")]
    url: String,
    #[arg(long, env = "TOWA_TOKEN", hide_env_values = true)]
    token: String,
    /// The Idempotency-Key of a request that needs one (default: random,
    /// so give one to retry safely).
    #[arg(long, global = true)]
    key: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Who the token speaks for.
    Whoami,
    #[command(subcommand)]
    Principal(PrincipalCmd),
    #[command(subcommand)]
    Token(TokenCmd),
    #[command(subcommand)]
    Project(ProjectCmd),
    #[command(subcommand)]
    Node(NodeCmd),
    #[command(subcommand)]
    Registry(RegistryCmd),
    #[command(subcommand)]
    Image(ImageCmd),
    #[command(subcommand)]
    Template(TemplateCmd),
    #[command(subcommand)]
    Machine(MachineCmd),
    /// Egress resources (operators): kanata's JSON or TOML for each, from a file. The API
    /// keeps them; a file is only what is sent.
    #[command(subcommand)]
    Egress(EgressCmd),
    /// Credentials: references to secrets kanata reads, for one slot.
    #[command(subcommand)]
    Credential(CredentialCmd),
    /// Grants: allow rules for a machine, until they expire or the machine goes.
    #[command(subcommand)]
    Grant(GrantCmd),
    /// Webhooks: a project's events, POSTed to a URL (a project admin's).
    #[command(subcommand)]
    Webhook(WebhookCmd),
    /// Runs a command in a machine; stdin, stdout and stderr are relayed.
    /// With --tty, in a terminal of its own.
    Exec {
        machine: String,
        #[arg(long, short)]
        tty: bool,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
    /// A shell in a terminal. Ctrl-] leaves it running.
    Shell {
        machine: String,
        #[arg(long, default_value = "/bin/sh")]
        shell: String,
    },
    /// Back to an exec: its output from --offset on.
    Attach {
        machine: String,
        exec: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// Without --tty, where stderr goes on from.
        #[arg(long, default_value_t = 0)]
        stderr_offset: u64,
        #[arg(long, short)]
        tty: bool,
    },
    #[command(subcommand)]
    File(FileCmd),
    #[command(subcommand)]
    Lease(LeaseCmd),
    /// An operation by ID.
    Operation { id: String },
    /// Events; with --follow, as they come.
    Events {
        #[arg(long)]
        after: Option<i64>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, short)]
        follow: bool,
    },
}

#[derive(Subcommand)]
enum PrincipalCmd {
    /// A new principal and its first token (operators).
    Create {
        name: String,
        #[arg(long, value_enum, default_value_t = PrincipalKind::Human)]
        kind: PrincipalKind,
        #[arg(long)]
        operator: bool,
    },
    Show {
        id: String,
    },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// A token narrowed from this one.
    Create {
        #[arg(long = "scope", required = true, value_enum)]
        scopes: Vec<Scope>,
        #[arg(long = "project")]
        projects: Vec<String>,
        #[arg(long)]
        expires_in_secs: Option<i64>,
        /// Delegate: another principal holds it.
        #[arg(long)]
        holder: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
    List,
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
enum ProjectCmd {
    Create {
        name: String,
    },
    List,
    Show {
        project: String,
    },
    /// Gives a principal a role.
    Member {
        project: String,
        principal: String,
        #[arg(value_enum)]
        role: Role,
    },
    Members {
        project: String,
    },
    /// The egress profile a machine gets when its creation names none (empty: none).
    DefaultProfile {
        project: String,
        profile: String,
    },
}

#[derive(Subcommand)]
enum NodeCmd {
    /// Registers a towa-node by its address (operators).
    Add {
        name: String,
        endpoint: String,
    },
    List,
    Show {
        id: String,
    },
}

#[derive(Subcommand)]
enum RegistryCmd {
    /// Allows importing from a registry host (operators).
    Allow {
        host: String,
    },
    Disallow {
        host: String,
    },
    List,
}

#[derive(Subcommand)]
enum ImageCmd {
    Import {
        project: String,
        reference: String,
        #[arg(long)]
        name: Option<String>,
    },
    List {
        project: String,
    },
    Show {
        id: String,
    },
    Rm {
        id: String,
    },
    /// Points a tag of the project at an image (an id or a name); templates made with
    /// `--image-tag` take the image it names when each machine is made.
    Tag {
        project: String,
        tag: String,
        image: String,
    },
    Untag {
        project: String,
        tag: String,
    },
    Tags {
        project: String,
    },
}

#[derive(Subcommand)]
enum TemplateCmd {
    Create {
        project: String,
        name: String,
        /// The image, an id or a name.
        #[arg(
            long,
            required_unless_present = "image_tag",
            conflicts_with = "image_tag"
        )]
        image: Option<String>,
        /// A tag to follow instead: each machine takes the image the tag names then.
        #[arg(long)]
        image_tag: Option<String>,
        #[arg(long = "class")]
        runtime_class: String,
        #[arg(long, default_value_t = 1)]
        vcpus: i64,
        #[arg(long, default_value_t = 1024)]
        memory_mib: i64,
        #[arg(long, default_value_t = 8)]
        disk_gib: i64,
        #[arg(long, value_enum, default_value_t = Network::None)]
        network: Network,
    },
    List {
        project: String,
    },
    Show {
        id: String,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum FileCmd {
    /// A file in a machine, to stdout.
    Get {
        machine: String,
        path: String,
    },
    /// Stdin to a file in a machine (replaced whole, or not at all).
    Put {
        machine: String,
        path: String,
        /// Octal.
        #[arg(long, default_value = "644")]
        mode: String,
        #[arg(long, default_value = "")]
        user: String,
    },
    Stat {
        machine: String,
        path: String,
    },
}

#[derive(Subcommand)]
enum LeaseCmd {
    /// "In use" until it runs out or is released.
    Create {
        machine: String,
        #[arg(long)]
        ttl_secs: i64,
        #[arg(long, default_value = "")]
        note: String,
    },
    List {
        machine: String,
    },
    Renew {
        id: String,
        #[arg(long)]
        ttl_secs: i64,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum MachineCmd {
    Create {
        project: String,
        #[arg(long)]
        template: String,
        #[arg(long)]
        name: Option<String>,
        /// Made, not started.
        #[arg(long)]
        stopped: bool,
        #[command(flatten)]
        egress: EgressArgs,
        #[command(flatten)]
        suspend: SuspendArgs,
    },
    List {
        project: String,
    },
    Show {
        id: String,
    },
    Start {
        id: String,
    },
    Stop {
        id: String,
    },
    /// Suspends a running machine: it comes back as it ran with `start`.
    Suspend {
        id: String,
    },
    /// Makes an image from a stopped machine's disk; the machine stays as it is until the
    /// image is ready.
    Commit {
        id: String,
        #[arg(long)]
        name: Option<String>,
        /// Points this tag at the image once it is ready.
        #[arg(long)]
        tag: Option<String>,
    },
    /// Changes the restore policy or the idle suspend.
    SetSuspend {
        id: String,
        #[command(flatten)]
        suspend: SuspendArgs,
        /// Never suspended for being idle.
        #[arg(long, conflicts_with = "idle_suspend_secs")]
        no_idle_suspend: bool,
    },
    Rm {
        id: String,
    },
    /// The machine's egress field, its grants, and what the nodes are sent for it.
    Egress {
        id: String,
    },
    /// Replaces the machine's egress field.
    SetEgress {
        id: String,
        #[command(flatten)]
        egress: EgressArgs,
    },
}

#[derive(clap::Args)]
struct SuspendArgs {
    /// What the node does when the image cannot be restored (another runtime version).
    #[arg(long, value_enum)]
    restore_policy: Option<RestorePolicy>,
    /// Suspended after this long idle with no lease (at least 60).
    #[arg(long)]
    idle_suspend_secs: Option<u64>,
}

impl SuspendArgs {
    fn fill(&self, v: &mut Value) {
        if let Some(p) = self.restore_policy {
            v["restore_policy"] = json!(spelled(p));
        }
        if let Some(s) = self.idle_suspend_secs {
            v["idle_suspend_secs"] = json!(s);
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum RestorePolicy {
    /// The restore fails and the image stays.
    Require,
    /// The machine boots afresh from its disk.
    #[value(name = "cold_boot")]
    ColdBoot,
}

#[derive(clap::Args)]
struct EgressArgs {
    /// The egress profile (default: the project's).
    #[arg(long = "egress-profile")]
    profile: Option<String>,
    /// An egress ruleset added after the profile's (again for more).
    #[arg(long = "egress-ruleset")]
    rulesets: Vec<String>,
    /// <ruleset>.<slot>=<credential ID> (again for more).
    #[arg(long = "credential", value_parser = slot_credential)]
    credentials: Vec<(String, String)>,
}

impl EgressArgs {
    fn json(&self) -> Option<Value> {
        if self.profile.is_none() && self.rulesets.is_empty() && self.credentials.is_empty() {
            return None;
        }
        let mut v = json!({});
        if let Some(p) = &self.profile {
            v["profile"] = json!(p);
        }
        if !self.rulesets.is_empty() {
            v["rulesets"] = json!(self.rulesets);
        }
        if !self.credentials.is_empty() {
            v["credentials"] = Value::Object(
                self.credentials
                    .iter()
                    .map(|(s, c)| (s.clone(), json!(c)))
                    .collect(),
            );
        }
        Some(v)
    }
}

fn field_file(s: &str) -> Result<(String, std::path::PathBuf), String> {
    s.split_once('=')
        .map(|(n, f)| (n.to_owned(), f.into()))
        .ok_or_else(|| "NAME=FILE".into())
}

/// A secret from a file or standard input, without the newline an editor or `echo` adds.
fn read_secret(path: Option<&std::path::Path>) -> String {
    use std::io::Read;
    let mut text = String::new();
    let r = match path {
        Some(p) => std::fs::File::open(p).and_then(|mut f| f.read_to_string(&mut text)),
        None => std::io::stdin().read_to_string(&mut text),
    };
    if let Err(e) = r {
        let from = path.map_or("standard input".into(), |p| p.display().to_string());
        eprintln!("towa: {from}: {e}");
        std::process::exit(1);
    }
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

fn slot_credential(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .ok_or_else(|| "<ruleset>.<slot>=<credential ID>".into())
}

/// The API's scopes (towa-api's auth::Scope), spelled as there.
#[derive(Clone, Copy, ValueEnum)]
enum Scope {
    #[value(name = "machines:read")]
    MachinesRead,
    #[value(name = "machines:write")]
    MachinesWrite,
    #[value(name = "machines:exec")]
    MachinesExec,
    #[value(name = "images:write")]
    ImagesWrite,
    #[value(name = "projects:admin")]
    ProjectsAdmin,
    #[value(name = "tokens:write")]
    TokensWrite,
    #[value(name = "credentials:write")]
    CredentialsWrite,
    #[value(name = "egress:grant")]
    EgressGrant,
    Operator,
}

#[derive(Clone, Copy, ValueEnum)]
enum Role {
    Viewer,
    Member,
    Admin,
}

#[derive(Clone, Copy, ValueEnum)]
enum Desired {
    Running,
    Stopped,
    Suspended,
}

#[derive(Clone, Copy, ValueEnum)]
enum PrincipalKind {
    Human,
    Service,
    Agent,
}

#[derive(Clone, Copy, ValueEnum)]
enum Network {
    None,
    Egress,
}

/// The kinds of egress resources, as in their paths.
#[derive(Clone, Copy, ValueEnum)]
enum EgressKind {
    SecretSources,
    Rulesets,
    Profiles,
}

/// How a ValueEnum is spelled on the command line, which is also the API's spelling.
fn spelled(v: impl ValueEnum) -> String {
    v.to_possible_value()
        .expect("not skipped")
        .get_name()
        .to_owned()
}

#[derive(Subcommand)]
enum EgressCmd {
    /// Writes a resource whole from a file (.json or .toml; - for JSON on stdin).
    Put {
        #[arg(value_enum)]
        kind: EgressKind,
        name: String,
        file: String,
        /// Accept that secrets reach more destinations.
        #[arg(long)]
        confirm_reach_growth: bool,
    },
    List {
        #[arg(value_enum)]
        kind: EgressKind,
    },
    Show {
        #[arg(value_enum)]
        kind: EgressKind,
        name: String,
    },
    Rm {
        #[arg(value_enum)]
        kind: EgressKind,
        name: String,
    },
}

#[derive(Subcommand)]
enum CredentialCmd {
    /// Registers a Credential for its owner (operators).
    Create {
        #[arg(long)]
        owner: String,
        /// The egress secret source.
        #[arg(long)]
        source: String,
        /// What the source looks up (an environment variable, a path, ...).
        #[arg(long = "ref")]
        reference: String,
        /// <ruleset>.<slot> it is for.
        #[arg(long)]
        slot: String,
        /// Shared with this project; personal without.
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Registers your own value as your own Credential; towa-broker holds it (stage 2a).
    /// The value is read from standard input, or from files: never from the command line.
    Store {
        /// <ruleset>.<slot> it is for.
        #[arg(long)]
        slot: String,
        /// The value from this file (one trailing newline dropped).
        #[arg(long, conflicts_with = "fields")]
        value_file: Option<std::path::PathBuf>,
        /// For a slot with fields: NAME=FILE (again for each field).
        #[arg(long = "field", value_parser = field_file)]
        fields: Vec<(String, std::path::PathBuf)>,
        /// Shared with this project (its admins); personal without.
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
    List,
    Show {
        id: String,
    },
    /// Machines lose it at the next version their node applies.
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
enum WebhookCmd {
    /// Prints the signing secret once (whsec_..., Standard Webhooks).
    Create {
        project: String,
        url: String,
        /// An event kind, or a prefix ending in * (again for more; every kind without).
        #[arg(long = "kind")]
        kinds: Vec<String>,
        #[arg(long)]
        description: Option<String>,
    },
    List {
        project: String,
    },
    Show {
        id: String,
    },
    /// Delivers again (from where it stopped) after it was turned off, or stops it.
    Enable {
        id: String,
        #[arg(long)]
        off: bool,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum GrantCmd {
    Create {
        machine: String,
        /// A host allowed (again for more).
        #[arg(long = "host", required = true)]
        hosts: Vec<String>,
        /// A port allowed (again for more; kanata's default without).
        #[arg(long = "port")]
        ports: Vec<u16>,
        /// Without it, until the machine is deleted.
        #[arg(long)]
        expires_in_secs: Option<i64>,
    },
    Rm {
        id: String,
    },
}

/// A resource file: JSON, or TOML (as kanata's own files are) by its extension.
fn read_resource(file: &str) -> Value {
    let text = if file == "-" {
        std::io::read_to_string(std::io::stdin()).unwrap_or_else(|e| fail(e))
    } else {
        std::fs::read_to_string(file).unwrap_or_else(|e| fail(format!("{file}: {e}")))
    };
    if file.ends_with(".toml") {
        let v: toml::Value = toml::from_str(&text).unwrap_or_else(|e| fail(format!("{file}: {e}")));
        serde_json::to_value(v).unwrap_or_else(|e| fail(e))
    } else {
        serde_json::from_str(&text).unwrap_or_else(|e| fail(format!("{file}: {e}")))
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

struct Client {
    http: reqwest::blocking::Client,
    url: String,
    token: String,
    key: Option<String>,
}

impl Client {
    fn key(&self) -> String {
        self.key.clone().unwrap_or_else(|| {
            let mut b = [0u8; 16];
            getrandom::fill(&mut b).expect("randomness");
            b.iter().map(|x| format!("{x:02x}")).collect()
        })
    }

    fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>, keyed: bool) -> Value {
        let mut r = self
            .http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(&self.token);
        if keyed {
            r = r.header("Idempotency-Key", self.key());
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().unwrap_or_else(|e| fail(e));
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            eprintln!("towa: {status}");
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            std::process::exit(1);
        }
        v
    }

    fn get(&self, path: &str) -> Value {
        self.call(reqwest::Method::GET, path, None, false)
    }
    fn post(&self, path: &str, body: Value) -> Value {
        self.call(reqwest::Method::POST, path, Some(body), true)
    }
    fn post_unkeyed(&self, path: &str, body: Value) -> Value {
        self.call(reqwest::Method::POST, path, Some(body), false)
    }
    fn put(&self, path: &str, body: Option<Value>) -> Value {
        self.call(reqwest::Method::PUT, path, body, false)
    }
    fn patch(&self, path: &str, body: Value) -> Value {
        self.call(reqwest::Method::PATCH, path, Some(body), false)
    }
    fn delete(&self, path: &str, keyed: bool) -> Value {
        self.call(reqwest::Method::DELETE, path, None, keyed)
    }

    /// Prints events as they come, from the SSE stream.
    fn follow(&self, after: Option<i64>, project: Option<String>) {
        let mut q = vec![];
        if let Some(a) = after {
            q.push(format!("after={a}"));
        }
        if let Some(p) = project {
            q.push(format!("project={p}"));
        }
        let http = reqwest::blocking::Client::builder()
            .timeout(None)
            .build()
            .unwrap();
        let resp = http
            .get(format!("{}/v1/events/stream?{}", self.url, q.join("&")))
            .bearer_auth(&self.token)
            .send()
            .unwrap_or_else(|e| fail(e));
        if !resp.status().is_success() {
            fail(format!("{}", resp.status()));
        }
        for line in BufReader::new(resp).lines() {
            let Ok(line) = line else { break };
            if let Some(data) = line.strip_prefix("data:") {
                println!("{}", data.trim());
            }
        }
    }
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("towa: {e}");
    std::process::exit(1);
}

const MIB: i64 = 1024 * 1024;

impl Client {
    fn access(&self, machine: &str, ops: &[Op]) -> data::Access {
        let ops: Vec<&str> = ops.iter().map(|o| o.as_str()).collect();
        let v = self.post_unkeyed(
            &format!("/v1/machines/{machine}/connect"),
            json!({"ops": ops}),
        );
        data::Access {
            machine: machine.to_owned(),
            endpoint: v["endpoint"].as_str().unwrap_or_default().to_owned(),
            token: v["token"].as_str().unwrap_or_default().to_owned(),
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| fail(e))
}

fn main() {
    let cli = Cli::parse();
    let c = Client {
        http: reqwest::blocking::Client::new(),
        url: cli.url.trim_end_matches('/').to_owned(),
        token: cli.token,
        key: cli.key,
    };
    let out = match cli.cmd {
        Cmd::Whoami => c.get("/v1/whoami"),
        Cmd::Principal(PrincipalCmd::Create { name, kind, operator }) => {
            c.post_unkeyed("/v1/principals", json!({"name": name, "kind": spelled(kind), "operator": operator}))
        }
        Cmd::Principal(PrincipalCmd::Show { id }) => c.get(&format!("/v1/principals/{id}")),
        Cmd::Token(TokenCmd::Create { scopes, projects, expires_in_secs, holder, description }) => c.post_unkeyed(
            "/v1/tokens",
            json!({
                "scopes": scopes.into_iter().map(spelled).collect::<Vec<_>>(),
                "projects": if projects.is_empty() { Value::Null } else { json!(projects) },
                "expires_in_secs": expires_in_secs,
                "holder": holder,
                "description": description,
            }),
        ),
        Cmd::Token(TokenCmd::List) => c.get("/v1/tokens"),
        Cmd::Token(TokenCmd::Revoke { id }) => c.delete(&format!("/v1/tokens/{id}"), false),
        Cmd::Project(ProjectCmd::Create { name }) => c.post("/v1/projects", json!({"name": name})),
        Cmd::Project(ProjectCmd::List) => c.get("/v1/projects"),
        Cmd::Project(ProjectCmd::Show { project }) => c.get(&format!("/v1/projects/{project}")),
        Cmd::Project(ProjectCmd::Member { project, principal, role }) => {
            c.put(&format!("/v1/projects/{project}/members/{principal}"), Some(json!({"role": spelled(role)})))
        }
        Cmd::Project(ProjectCmd::Members { project }) => c.get(&format!("/v1/projects/{project}/members")),
        Cmd::Project(ProjectCmd::DefaultProfile { project, profile }) => c.patch(
            &format!("/v1/projects/{project}"),
            json!({"default_profile": if profile.is_empty() { Value::Null } else { json!(profile) }}),
        ),
        Cmd::Node(NodeCmd::Add { name, endpoint }) => c.post("/v1/nodes", json!({"name": name, "endpoint": endpoint})),
        Cmd::Node(NodeCmd::List) => c.get("/v1/nodes"),
        Cmd::Node(NodeCmd::Show { id }) => c.get(&format!("/v1/nodes/{id}")),
        Cmd::Registry(RegistryCmd::Allow { host }) => c.put(&format!("/v1/registries/{host}"), None),
        Cmd::Registry(RegistryCmd::Disallow { host }) => c.delete(&format!("/v1/registries/{host}"), false),
        Cmd::Registry(RegistryCmd::List) => c.get("/v1/registries"),
        Cmd::Image(ImageCmd::Import { project, reference, name }) => {
            c.post(&format!("/v1/projects/{project}/images"), json!({"reference": reference, "name": name}))
        }
        Cmd::Image(ImageCmd::List { project }) => c.get(&format!("/v1/projects/{project}/images")),
        Cmd::Image(ImageCmd::Show { id }) => c.get(&format!("/v1/images/{id}")),
        Cmd::Image(ImageCmd::Rm { id }) => c.delete(&format!("/v1/images/{id}"), true),
        Cmd::Image(ImageCmd::Tag { project, tag, image }) => c.call(
            reqwest::Method::PUT,
            &format!("/v1/projects/{project}/image-tags/{tag}"),
            Some(json!({"image": image})),
            true,
        ),
        Cmd::Image(ImageCmd::Untag { project, tag }) => c.delete(&format!("/v1/projects/{project}/image-tags/{tag}"), false),
        Cmd::Image(ImageCmd::Tags { project }) => c.get(&format!("/v1/projects/{project}/image-tags")),
        Cmd::Template(TemplateCmd::Create { project, name, image, image_tag, runtime_class, vcpus, memory_mib, disk_gib, network }) => {
            let mut body = json!({"name": name, "runtime_class": runtime_class, "network": spelled(network),
                                  "resources": {"vcpus": vcpus, "memory_bytes": memory_mib * MIB, "disk_bytes": disk_gib * 1024 * MIB}});
            match (image, image_tag) {
                (_, Some(t)) => body["image_tag"] = json!(t),
                (Some(i), None) => body["image"] = json!(i),
                (None, None) => unreachable!("clap requires one"),
            }
            c.post(&format!("/v1/projects/{project}/templates"), body)
        }
        Cmd::Template(TemplateCmd::List { project }) => c.get(&format!("/v1/projects/{project}/templates")),
        Cmd::Template(TemplateCmd::Show { id }) => c.get(&format!("/v1/templates/{id}")),
        Cmd::Template(TemplateCmd::Rm { id }) => c.delete(&format!("/v1/templates/{id}"), false),
        Cmd::Machine(MachineCmd::Create { project, template, name, stopped, egress, suspend }) => {
            let mut body = json!({"template": template, "name": name,
                                  "desired_state": spelled(if stopped { Desired::Stopped } else { Desired::Running }),
                                  "egress": egress.json()});
            suspend.fill(&mut body);
            c.post(&format!("/v1/projects/{project}/machines"), body)
        }
        Cmd::Machine(MachineCmd::List { project }) => c.get(&format!("/v1/projects/{project}/machines")),
        Cmd::Machine(MachineCmd::Show { id }) => c.get(&format!("/v1/machines/{id}")),
        Cmd::Machine(MachineCmd::Start { id }) => c.patch(&format!("/v1/machines/{id}"), json!({"desired_state": spelled(Desired::Running)})),
        Cmd::Machine(MachineCmd::Stop { id }) => c.patch(&format!("/v1/machines/{id}"), json!({"desired_state": spelled(Desired::Stopped)})),
        Cmd::Machine(MachineCmd::Suspend { id }) => c.patch(&format!("/v1/machines/{id}"), json!({"desired_state": spelled(Desired::Suspended)})),
        Cmd::Machine(MachineCmd::Commit { id, name, tag }) => {
            c.post(&format!("/v1/machines/{id}/commit"), json!({"name": name, "tag": tag}))
        }
        Cmd::Machine(MachineCmd::SetSuspend { id, suspend, no_idle_suspend }) => {
            let mut body = json!({});
            suspend.fill(&mut body);
            if no_idle_suspend {
                body["idle_suspend_secs"] = Value::Null;
            }
            c.patch(&format!("/v1/machines/{id}"), body)
        }
        Cmd::Machine(MachineCmd::Rm { id }) => c.delete(&format!("/v1/machines/{id}"), false),
        Cmd::Machine(MachineCmd::Egress { id }) => c.get(&format!("/v1/machines/{id}/egress")),
        Cmd::Machine(MachineCmd::SetEgress { id, egress }) => {
            c.put(&format!("/v1/machines/{id}/egress"), Some(egress.json().unwrap_or_else(|| json!({}))))
        }
        Cmd::Egress(EgressCmd::Put { kind, name, file, confirm_reach_growth }) => {
            let q = if confirm_reach_growth { "?confirm_reach_growth=true" } else { "" };
            c.put(&format!("/v1/egress/{}/{name}{q}", spelled(kind)), Some(read_resource(&file)))
        }
        Cmd::Egress(EgressCmd::List { kind }) => c.get(&format!("/v1/egress/{}", spelled(kind))),
        Cmd::Egress(EgressCmd::Show { kind, name }) => c.get(&format!("/v1/egress/{}/{name}", spelled(kind))),
        Cmd::Egress(EgressCmd::Rm { kind, name }) => c.delete(&format!("/v1/egress/{}/{name}", spelled(kind)), false),
        Cmd::Credential(CredentialCmd::Create { owner, source, reference, slot, project, description }) => c.post(
            "/v1/credentials",
            json!({"owner": owner, "source": source, "ref": reference, "slot": slot,
                   "project": project, "description": description}),
        ),
        Cmd::Credential(CredentialCmd::Store { slot, value_file, fields, project, description }) => {
            let mut body = json!({"slot": slot, "project": project, "description": description});
            if fields.is_empty() {
                body["value"] = json!(read_secret(value_file.as_deref()));
            } else {
                body["fields"] = Value::Object(
                    fields
                        .iter()
                        .map(|(n, f)| (n.clone(), json!(read_secret(Some(f)))))
                        .collect(),
                );
            }
            c.post("/v1/credentials", body)
        }
        Cmd::Credential(CredentialCmd::List) => c.get("/v1/credentials"),
        Cmd::Credential(CredentialCmd::Show { id }) => c.get(&format!("/v1/credentials/{id}")),
        Cmd::Credential(CredentialCmd::Revoke { id }) => c.delete(&format!("/v1/credentials/{id}"), false),
        Cmd::Grant(GrantCmd::Create { machine, hosts, ports, expires_in_secs }) => {
            let mut rule = json!({"hosts": hosts});
            if !ports.is_empty() {
                rule["ports"] = json!(ports);
            }
            c.post(
                &format!("/v1/machines/{machine}/egress/grants"),
                json!({"allow": [rule], "expires_ms": expires_in_secs.map(|s| now_ms() + s * 1000)}),
            )
        }
        Cmd::Grant(GrantCmd::Rm { id }) => c.delete(&format!("/v1/grants/{id}"), false),
        Cmd::Webhook(WebhookCmd::Create { project, url, kinds, description }) => c.post(
            &format!("/v1/projects/{project}/webhooks"),
            json!({"url": url, "kinds": kinds, "description": description}),
        ),
        Cmd::Webhook(WebhookCmd::List { project }) => c.get(&format!("/v1/projects/{project}/webhooks")),
        Cmd::Webhook(WebhookCmd::Show { id }) => c.get(&format!("/v1/webhooks/{id}")),
        Cmd::Webhook(WebhookCmd::Enable { id, off }) => {
            c.patch(&format!("/v1/webhooks/{id}"), json!({"enabled": !off}))
        }
        Cmd::Webhook(WebhookCmd::Rm { id }) => c.delete(&format!("/v1/webhooks/{id}"), false),
        Cmd::Exec { machine, tty, argv } => {
            let a = c.access(&machine, &[Op::Exec]);
            runtime().block_on(data::run(a, data::start(&machine, argv, tty), tty))
        }
        Cmd::Shell { machine, shell } => {
            if !data::stdin_is_terminal() {
                fail("shell needs a terminal; use exec for a command");
            }
            let a = c.access(&machine, &[Op::Exec]);
            runtime().block_on(data::run(a, data::start(&machine, vec![shell], true), true))
        }
        Cmd::Attach { machine, exec, offset, stderr_offset, tty } => {
            let a = c.access(&machine, &[Op::Exec]);
            let first = data::attach(&machine, &exec, offset, stderr_offset, tty);
            runtime().block_on(data::run(a, first, tty))
        }
        Cmd::File(FileCmd::Get { machine, path }) => {
            let a = c.access(&machine, &[Op::Files]);
            runtime().block_on(data::get(a, path));
            return;
        }
        Cmd::File(FileCmd::Put { machine, path, mode, user }) => {
            let mode = u32::from_str_radix(&mode, 8).unwrap_or_else(|_| fail("--mode is octal"));
            let a = c.access(&machine, &[Op::Files]);
            json!({"size": runtime().block_on(data::put(a, path, mode, user))})
        }
        Cmd::File(FileCmd::Stat { machine, path }) => {
            let a = c.access(&machine, &[Op::Files]);
            runtime().block_on(data::stat(a, path))
        }
        Cmd::Lease(LeaseCmd::Create { machine, ttl_secs, note }) => {
            c.post_unkeyed(&format!("/v1/machines/{machine}/leases"), json!({"ttl_secs": ttl_secs, "note": note}))
        }
        Cmd::Lease(LeaseCmd::List { machine }) => c.get(&format!("/v1/machines/{machine}/leases")),
        Cmd::Lease(LeaseCmd::Renew { id, ttl_secs }) => c.put(&format!("/v1/leases/{id}"), Some(json!({"ttl_secs": ttl_secs}))),
        Cmd::Lease(LeaseCmd::Rm { id }) => c.delete(&format!("/v1/leases/{id}"), false),
        Cmd::Operation { id } => c.get(&format!("/v1/operations/{id}")),
        Cmd::Events { after, project, follow } => {
            if follow {
                c.follow(after, project);
                return;
            }
            let mut q = vec![];
            if let Some(a) = after {
                q.push(format!("after={a}"));
            }
            if let Some(p) = project {
                q.push(format!("project={p}"));
            }
            c.get(&format!("/v1/events?{}", q.join("&")))
        }
    };
    if !out.is_null() {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    }
}
