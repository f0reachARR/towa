//! towa: the minimal CLI. It only calls the API; answers are printed as
//! JSON.
//!
//! TOWA_URL and TOWA_TOKEN (or --url and --token) say where and as whom.

use std::io::{BufRead, BufReader};

use clap::{Parser, Subcommand};
use serde_json::{Value, json};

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
        #[arg(long, default_value = "human")]
        kind: String,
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
        #[arg(long = "scope", required = true)]
        scopes: Vec<String>,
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
    /// Gives a principal a role (viewer, member, admin).
    Member {
        project: String,
        principal: String,
        role: String,
    },
    Members {
        project: String,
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
}

#[derive(Subcommand)]
enum TemplateCmd {
    Create {
        project: String,
        name: String,
        #[arg(long)]
        image: String,
        #[arg(long = "class")]
        runtime_class: String,
        #[arg(long, default_value_t = 1)]
        vcpus: i64,
        #[arg(long, default_value_t = 1024)]
        memory_mib: i64,
        #[arg(long, default_value_t = 8)]
        disk_gib: i64,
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
    Rm {
        id: String,
    },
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
            c.post_unkeyed("/v1/principals", json!({"name": name, "kind": kind, "operator": operator}))
        }
        Cmd::Principal(PrincipalCmd::Show { id }) => c.get(&format!("/v1/principals/{id}")),
        Cmd::Token(TokenCmd::Create { scopes, projects, expires_in_secs, holder, description }) => c.post_unkeyed(
            "/v1/tokens",
            json!({
                "scopes": scopes,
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
            c.put(&format!("/v1/projects/{project}/members/{principal}"), Some(json!({"role": role})))
        }
        Cmd::Project(ProjectCmd::Members { project }) => c.get(&format!("/v1/projects/{project}/members")),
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
        Cmd::Template(TemplateCmd::Create { project, name, image, runtime_class, vcpus, memory_mib, disk_gib }) => c.post(
            &format!("/v1/projects/{project}/templates"),
            json!({"name": name, "image": image, "runtime_class": runtime_class,
                   "resources": {"vcpus": vcpus, "memory_bytes": memory_mib * MIB, "disk_bytes": disk_gib * 1024 * MIB}}),
        ),
        Cmd::Template(TemplateCmd::List { project }) => c.get(&format!("/v1/projects/{project}/templates")),
        Cmd::Template(TemplateCmd::Show { id }) => c.get(&format!("/v1/templates/{id}")),
        Cmd::Template(TemplateCmd::Rm { id }) => c.delete(&format!("/v1/templates/{id}"), false),
        Cmd::Machine(MachineCmd::Create { project, template, name, stopped }) => c.post(
            &format!("/v1/projects/{project}/machines"),
            json!({"template": template, "name": name, "desired_state": if stopped { "stopped" } else { "running" }}),
        ),
        Cmd::Machine(MachineCmd::List { project }) => c.get(&format!("/v1/projects/{project}/machines")),
        Cmd::Machine(MachineCmd::Show { id }) => c.get(&format!("/v1/machines/{id}")),
        Cmd::Machine(MachineCmd::Start { id }) => c.patch(&format!("/v1/machines/{id}"), json!({"desired_state": "running"})),
        Cmd::Machine(MachineCmd::Stop { id }) => c.patch(&format!("/v1/machines/{id}"), json!({"desired_state": "stopped"})),
        Cmd::Machine(MachineCmd::Rm { id }) => c.delete(&format!("/v1/machines/{id}"), false),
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
