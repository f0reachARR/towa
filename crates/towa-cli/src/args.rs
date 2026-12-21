//! The command line: the subcommands, their arguments, and the spellings the API shares.

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "towa", about = "The towa API from the command line")]
pub struct Cli {
    #[arg(long, env = "TOWA_URL", default_value = "http://127.0.0.1:7400")]
    pub url: String,
    #[arg(long, env = "TOWA_TOKEN", hide_env_values = true)]
    pub token: String,
    /// The Idempotency-Key of a request that needs one (default: random,
    /// so give one to retry safely).
    #[arg(long, global = true)]
    pub key: Option<String>,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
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
    /// OAuth Apps to log in to outside the machine (operators write them; stage 2g).
    #[command(subcommand, name = "oauth-app")]
    OauthApp(OauthAppCmd),
    /// Which brokers outside towa may name a secret source on the source API (operators;
    /// stage 2h).
    #[command(subcommand, name = "source-client")]
    SourceClient(SourceClientCmd),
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
    /// A machine's execs, the newest first: the running ones and the finished ones it keeps
    /// (until it stops), with where each output ends, to attach to one again.
    Execs {
        machine: String,
        /// Only the running ones.
        #[arg(long)]
        running: bool,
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
    /// Forwards local TCP ports to ports on the machine's loopback: [ADDR:]LOCAL:REMOTE, ADDR
    /// 127.0.0.1 unless given, LOCAL 0 for a free port (printed). Until Ctrl-C.
    #[command(name = "port-forward")]
    PortForward {
        machine: String,
        #[arg(required = true, value_name = "[ADDR:]LOCAL:REMOTE", value_parser = crate::port::parse_mapping)]
        mappings: Vec<crate::port::Mapping>,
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
pub enum PrincipalCmd {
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
pub enum TokenCmd {
    /// A token narrowed from this one.
    Create {
        #[arg(long = "scope", required = true, value_enum)]
        scopes: Vec<Scope>,
        #[arg(long = "project")]
        projects: Vec<String>,
        #[arg(long)]
        expires_in_secs: Option<i64>,
        /// Delegate: another principal holds it (a service; anyone from an operator's token).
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
pub enum ProjectCmd {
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
    /// The egress profiles and rulesets members may choose without egress:grant, besides the
    /// default profile. A list given replaces the project's whole; one not given stays.
    Allowed {
        project: String,
        #[arg(long = "profile")]
        profiles: Vec<String>,
        #[arg(long = "ruleset")]
        rulesets: Vec<String>,
        /// Empty the profiles' list.
        #[arg(long, conflicts_with = "profiles")]
        no_profiles: bool,
        /// Empty the rulesets' list.
        #[arg(long, conflicts_with = "rulesets")]
        no_rulesets: bool,
    },
}

#[derive(Subcommand)]
pub enum NodeCmd {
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
pub enum RegistryCmd {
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
pub enum ImageCmd {
    Import {
        project: String,
        reference: String,
        #[arg(long)]
        name: Option<String>,
        /// The default user of exec and file writes in its machines (name, uid, name:group or
        /// uid:gid), in place of the image config's User.
        #[arg(long)]
        user: Option<String>,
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
pub enum TemplateCmd {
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
pub enum FileCmd {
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
pub enum LeaseCmd {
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
pub enum MachineCmd {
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
        /// A principal (ID or name) who may operate it too (again for more). Without any,
        /// nor --shared-with-project, the machine is personal.
        #[arg(long = "shared-with")]
        shared_with: Vec<String>,
        /// Everyone with a role in the project may operate it.
        #[arg(long)]
        shared_with_project: bool,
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
        /// The image's default user (name, uid, name:group or uid:gid), in place of the
        /// machine's image's.
        #[arg(long)]
        user: Option<String>,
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
    /// Replaces who else may operate a root machine and its descendants. With none (a
    /// personal machine) it holds its egress principal's own Credentials; once shared, it
    /// stays shared.
    Share {
        id: String,
        /// Principals (IDs or names).
        principals: Vec<String>,
        /// Everyone with a role in the project.
        #[arg(long)]
        project: bool,
    },
}

/// A machine's creation's list: none when nothing is given (a machine made with a machine's
/// token follows its root's, and may not name one).
pub fn creation_shared_with(principals: &[String], project: bool) -> Value {
    if principals.is_empty() && !project {
        return Value::Null;
    }
    shared_with(principals, project)
}

/// A list of who may operate a machine, as towa-api takes it.
pub fn shared_with(principals: &[String], project: bool) -> Value {
    let mut list: Vec<&str> = principals.iter().map(String::as_str).collect();
    if project {
        list.push(SHARED_WITH_PROJECT);
    }
    json!(list)
}

/// The list's entry for the whole project (towa-api's `sharing::PROJECT`).
const SHARED_WITH_PROJECT: &str = "project";

#[derive(clap::Args)]
pub struct SuspendArgs {
    /// What the node does when the image cannot be restored (another runtime version).
    #[arg(long, value_enum)]
    restore_policy: Option<RestorePolicy>,
    /// Suspended after this long idle with no lease (at least 60).
    #[arg(long)]
    idle_suspend_secs: Option<u64>,
}

impl SuspendArgs {
    pub fn fill(&self, v: &mut Value) {
        if let Some(p) = self.restore_policy {
            v["restore_policy"] = json!(spelled(p));
        }
        if let Some(s) = self.idle_suspend_secs {
            v["idle_suspend_secs"] = json!(s);
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum RestorePolicy {
    /// The restore fails and the image stays.
    Require,
    /// The machine boots afresh from its disk.
    #[value(name = "cold_boot")]
    ColdBoot,
}

#[derive(clap::Args)]
pub struct EgressArgs {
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
    pub fn json(&self) -> Option<Value> {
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

pub fn field_file(s: &str) -> Result<(String, std::path::PathBuf), String> {
    s.split_once('=')
        .map(|(n, f)| (n.to_owned(), f.into()))
        .ok_or_else(|| "NAME=FILE".into())
}

pub fn slot_credential(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .ok_or_else(|| "<ruleset>.<slot>=<credential ID>".into())
}

/// The API's scopes (towa-api's auth::Scope), spelled as there.
#[derive(Clone, Copy, ValueEnum)]
pub enum Scope {
    #[value(name = "machines:read")]
    MachinesRead,
    #[value(name = "machines:write")]
    MachinesWrite,
    #[value(name = "machines:exec")]
    MachinesExec,
    /// Port forwarding only (machines:exec implies it).
    #[value(name = "machines:port")]
    MachinesPort,
    #[value(name = "images:write")]
    ImagesWrite,
    #[value(name = "projects:admin")]
    ProjectsAdmin,
    #[value(name = "tokens:write")]
    TokensWrite,
    /// Reading one's own Credentials (credentials:write implies it).
    #[value(name = "credentials:read")]
    CredentialsRead,
    #[value(name = "credentials:write")]
    CredentialsWrite,
    #[value(name = "egress:grant")]
    EgressGrant,
    Operator,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Role {
    Viewer,
    Member,
    Admin,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Desired {
    Running,
    Stopped,
    Suspended,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum PrincipalKind {
    Human,
    Service,
    Agent,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Network {
    None,
    Egress,
}

/// The kinds of egress resources, as in their paths.
#[derive(Clone, Copy, ValueEnum)]
pub enum EgressKind {
    SecretSources,
    Rulesets,
    Profiles,
}

/// A login's states (towa-api's `logins::LoginState`) the CLI tells apart, spelled as there.
pub const LOGIN_PENDING: &str = "pending";
pub const LOGIN_COMPLETED: &str = "completed";

/// How a ValueEnum is spelled on the command line, which is also the API's spelling.
pub fn spelled(v: impl ValueEnum) -> String {
    v.to_possible_value()
        .expect("not skipped")
        .get_name()
        .to_owned()
}

#[derive(Subcommand)]
pub enum EgressCmd {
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
pub enum CredentialCmd {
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
    /// Logs in to an OAuth App outside the machine (GitHub's device flow): prints where to
    /// enter the code, waits until the login ends, and prints it. The token becomes your
    /// Credential (or the project's, or replaces the value of --credential).
    Login {
        /// The OAuth App.
        app: String,
        /// Shared with this project (its admins); personal without.
        #[arg(long, conflicts_with = "credential")]
        project: Option<String>,
        /// A Credential an earlier login of the app made: its value is replaced.
        #[arg(long)]
        credential: Option<String>,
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
pub enum OauthAppCmd {
    /// Writes an OAuth App whole from a file (.json or .toml; - for JSON on stdin):
    /// client_id, slot, and optionally field, device_authorization_url and token_url.
    Put {
        name: String,
        #[arg(long)]
        file: String,
    },
    List,
    Show {
        name: String,
    },
    Rm {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum SourceClientCmd {
    /// Writes the registration whole: the brokers' client certificate names, and whether a
    /// broker on the Unix socket may name it. Its open Watch streams close.
    Put {
        /// A secret source of type grpc.
        source: String,
        /// A DNS name of a broker's client certificate (again for more).
        #[arg(long = "name")]
        names: Vec<String>,
        /// A broker on the Unix socket may name it.
        #[arg(long)]
        unix: bool,
    },
    Show {
        source: String,
    },
    Rm {
        source: String,
    },
}

#[derive(Subcommand)]
pub enum WebhookCmd {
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
pub enum GrantCmd {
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
