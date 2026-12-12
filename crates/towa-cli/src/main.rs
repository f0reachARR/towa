//! towa: the minimal CLI. It only calls the API; answers are printed as
//! JSON.
//!
//! TOWA_URL and TOWA_TOKEN (or --url and --token) say where and as whom.
//! exec, shell, attach, execs, file and port-forward get a token from towa-api, then talk to the
//! machine's node directly.

mod args;
mod client;
mod data;
mod port;

use clap::Parser;
use serde_json::{Value, json};
use towa_node_proto::data_token::Op;

use args::*;
use client::Client;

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

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("towa: {e}");
    std::process::exit(1);
}

const MIB: i64 = 1024 * 1024;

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
    let out = run(&c, cli.cmd);
    if !out.is_null() {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    }
}

/// What a command answers, to print; null for one that printed what it had already (or
/// nothing).
fn run(c: &Client, cmd: Cmd) -> Value {
    match cmd {
        Cmd::Whoami => c.get("/v1/whoami"),
        Cmd::Principal(cmd) => principal(c, cmd),
        Cmd::Token(cmd) => token(c, cmd),
        Cmd::Project(cmd) => project(c, cmd),
        Cmd::Node(cmd) => node(c, cmd),
        Cmd::Registry(cmd) => registry(c, cmd),
        Cmd::Image(cmd) => image(c, cmd),
        Cmd::Template(cmd) => template(c, cmd),
        Cmd::Machine(cmd) => machine(c, cmd),
        Cmd::Egress(cmd) => egress(c, cmd),
        Cmd::Credential(cmd) => credential(c, cmd),
        Cmd::Grant(cmd) => grant(c, cmd),
        Cmd::Webhook(cmd) => webhook(c, cmd),
        Cmd::OauthApp(cmd) => oauth_app(c, cmd),
        Cmd::SourceClient(cmd) => source_client(c, cmd),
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
        Cmd::Attach {
            machine,
            exec,
            offset,
            stderr_offset,
            tty,
        } => {
            let a = c.access(&machine, &[Op::Exec]);
            let first = data::attach(&machine, &exec, offset, stderr_offset, tty);
            runtime().block_on(data::run(a, first, tty))
        }
        Cmd::Execs { machine, running } => {
            let a = c.access(&machine, &[Op::Exec]);
            runtime().block_on(data::list(a, running))
        }
        Cmd::PortForward { machine, mappings } => {
            let a = c.access(&machine, &[Op::Port]);
            runtime().block_on(port::forward(c.clone(), a, mappings))
        }
        Cmd::File(cmd) => file(c, cmd),
        Cmd::Lease(cmd) => lease(c, cmd),
        Cmd::Operation { id } => c.get(&format!("/v1/operations/{id}")),
        Cmd::Events {
            after,
            project,
            follow,
        } => events(c, after, project, follow),
    }
}

fn principal(c: &Client, cmd: PrincipalCmd) -> Value {
    match cmd {
        PrincipalCmd::Create {
            name,
            kind,
            operator,
        } => c.post_unkeyed(
            "/v1/principals",
            json!({"name": name, "kind": spelled(kind), "operator": operator}),
        ),
        PrincipalCmd::Show { id } => c.get(&format!("/v1/principals/{id}")),
    }
}

fn token(c: &Client, cmd: TokenCmd) -> Value {
    match cmd {
        TokenCmd::Create {
            scopes,
            projects,
            expires_in_secs,
            holder,
            description,
        } => c.post_unkeyed(
            "/v1/tokens",
            json!({
                "scopes": scopes.into_iter().map(spelled).collect::<Vec<_>>(),
                "projects": if projects.is_empty() { Value::Null } else { json!(projects) },
                "expires_in_secs": expires_in_secs,
                "holder": holder,
                "description": description,
            }),
        ),
        TokenCmd::List => c.get("/v1/tokens"),
        TokenCmd::Revoke { id } => c.delete(&format!("/v1/tokens/{id}"), false),
    }
}

fn project(c: &Client, cmd: ProjectCmd) -> Value {
    match cmd {
        ProjectCmd::Create { name } => c.post("/v1/projects", json!({"name": name})),
        ProjectCmd::List => c.get("/v1/projects"),
        ProjectCmd::Show { project } => c.get(&format!("/v1/projects/{project}")),
        ProjectCmd::Member { project, principal, role } => {
            c.put(&format!("/v1/projects/{project}/members/{principal}"), Some(json!({"role": spelled(role)})))
        }
        ProjectCmd::Members { project } => c.get(&format!("/v1/projects/{project}/members")),
        ProjectCmd::DefaultProfile { project, profile } => c.patch(
            &format!("/v1/projects/{project}"),
            json!({"default_profile": if profile.is_empty() { Value::Null } else { json!(profile) }}),
        ),
    }
}

fn node(c: &Client, cmd: NodeCmd) -> Value {
    match cmd {
        NodeCmd::Add { name, endpoint } => {
            c.post("/v1/nodes", json!({"name": name, "endpoint": endpoint}))
        }
        NodeCmd::List => c.get("/v1/nodes"),
        NodeCmd::Show { id } => c.get(&format!("/v1/nodes/{id}")),
    }
}

fn registry(c: &Client, cmd: RegistryCmd) -> Value {
    match cmd {
        RegistryCmd::Allow { host } => c.put(&format!("/v1/registries/{host}"), None),
        RegistryCmd::Disallow { host } => c.delete(&format!("/v1/registries/{host}"), false),
        RegistryCmd::List => c.get("/v1/registries"),
    }
}

fn image(c: &Client, cmd: ImageCmd) -> Value {
    match cmd {
        ImageCmd::Import {
            project,
            reference,
            name,
            user,
        } => c.post(
            &format!("/v1/projects/{project}/images"),
            json!({"reference": reference, "name": name, "user": user}),
        ),
        ImageCmd::List { project } => c.get(&format!("/v1/projects/{project}/images")),
        ImageCmd::Show { id } => c.get(&format!("/v1/images/{id}")),
        ImageCmd::Rm { id } => c.delete(&format!("/v1/images/{id}"), true),
        ImageCmd::Tag {
            project,
            tag,
            image,
        } => c.call(
            reqwest::Method::PUT,
            &format!("/v1/projects/{project}/image-tags/{tag}"),
            Some(json!({"image": image})),
            true,
        ),
        ImageCmd::Untag { project, tag } => {
            c.delete(&format!("/v1/projects/{project}/image-tags/{tag}"), false)
        }
        ImageCmd::Tags { project } => c.get(&format!("/v1/projects/{project}/image-tags")),
    }
}

fn template(c: &Client, cmd: TemplateCmd) -> Value {
    match cmd {
        TemplateCmd::Create {
            project,
            name,
            image,
            image_tag,
            runtime_class,
            vcpus,
            memory_mib,
            disk_gib,
            network,
        } => {
            let mut body = json!({"name": name, "runtime_class": runtime_class, "network": spelled(network),
                                  "resources": {"vcpus": vcpus, "memory_bytes": memory_mib * MIB, "disk_bytes": disk_gib * 1024 * MIB}});
            match (image, image_tag) {
                (_, Some(t)) => body["image_tag"] = json!(t),
                (Some(i), None) => body["image"] = json!(i),
                (None, None) => unreachable!("clap requires one"),
            }
            c.post(&format!("/v1/projects/{project}/templates"), body)
        }
        TemplateCmd::List { project } => c.get(&format!("/v1/projects/{project}/templates")),
        TemplateCmd::Show { id } => c.get(&format!("/v1/templates/{id}")),
        TemplateCmd::Rm { id } => c.delete(&format!("/v1/templates/{id}"), false),
    }
}

fn machine(c: &Client, cmd: MachineCmd) -> Value {
    match cmd {
        MachineCmd::Create {
            project,
            template,
            name,
            stopped,
            egress,
            suspend,
            shared_with,
            shared_with_project,
        } => {
            let mut body = json!({"template": template, "name": name,
                                  "desired_state": spelled(if stopped { Desired::Stopped } else { Desired::Running }),
                                  "egress": egress.json(),
                                  "shared_with": args::creation_shared_with(&shared_with, shared_with_project)});
            suspend.fill(&mut body);
            c.post(&format!("/v1/projects/{project}/machines"), body)
        }
        MachineCmd::List { project } => c.get(&format!("/v1/projects/{project}/machines")),
        MachineCmd::Show { id } => c.get(&format!("/v1/machines/{id}")),
        MachineCmd::Start { id } => c.patch(
            &format!("/v1/machines/{id}"),
            json!({"desired_state": spelled(Desired::Running)}),
        ),
        MachineCmd::Stop { id } => c.patch(
            &format!("/v1/machines/{id}"),
            json!({"desired_state": spelled(Desired::Stopped)}),
        ),
        MachineCmd::Suspend { id } => c.patch(
            &format!("/v1/machines/{id}"),
            json!({"desired_state": spelled(Desired::Suspended)}),
        ),
        MachineCmd::Commit {
            id,
            name,
            tag,
            user,
        } => c.post(
            &format!("/v1/machines/{id}/commit"),
            json!({"name": name, "tag": tag, "user": user}),
        ),
        MachineCmd::SetSuspend {
            id,
            suspend,
            no_idle_suspend,
        } => {
            let mut body = json!({});
            suspend.fill(&mut body);
            if no_idle_suspend {
                body["idle_suspend_secs"] = Value::Null;
            }
            c.patch(&format!("/v1/machines/{id}"), body)
        }
        MachineCmd::Rm { id } => c.delete(&format!("/v1/machines/{id}"), false),
        MachineCmd::Egress { id } => c.get(&format!("/v1/machines/{id}/egress")),
        MachineCmd::SetEgress { id, egress } => c.put(
            &format!("/v1/machines/{id}/egress"),
            Some(egress.json().unwrap_or_else(|| json!({}))),
        ),
        MachineCmd::Share {
            id,
            principals,
            project,
        } => c.put(
            &format!("/v1/machines/{id}/shared-with"),
            Some(json!({"shared_with": args::shared_with(&principals, project)})),
        ),
    }
}

fn egress(c: &Client, cmd: EgressCmd) -> Value {
    match cmd {
        EgressCmd::Put {
            kind,
            name,
            file,
            confirm_reach_growth,
        } => {
            let q = if confirm_reach_growth {
                "?confirm_reach_growth=true"
            } else {
                ""
            };
            c.put(
                &format!("/v1/egress/{}/{name}{q}", spelled(kind)),
                Some(read_resource(&file)),
            )
        }
        EgressCmd::List { kind } => c.get(&format!("/v1/egress/{}", spelled(kind))),
        EgressCmd::Show { kind, name } => c.get(&format!("/v1/egress/{}/{name}", spelled(kind))),
        EgressCmd::Rm { kind, name } => {
            c.delete(&format!("/v1/egress/{}/{name}", spelled(kind)), false)
        }
    }
}

fn credential(c: &Client, cmd: CredentialCmd) -> Value {
    match cmd {
        CredentialCmd::Create {
            owner,
            source,
            reference,
            slot,
            project,
            description,
        } => c.post(
            "/v1/credentials",
            json!({"owner": owner, "source": source, "ref": reference, "slot": slot,
                   "project": project, "description": description}),
        ),
        CredentialCmd::Store {
            slot,
            value_file,
            fields,
            project,
            description,
        } => {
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
        CredentialCmd::Login {
            app,
            project,
            credential,
            description,
        } => login(c, &app, project, credential, &description),
        CredentialCmd::List => c.get("/v1/credentials"),
        CredentialCmd::Show { id } => c.get(&format!("/v1/credentials/{id}")),
        CredentialCmd::Revoke { id } => c.delete(&format!("/v1/credentials/{id}"), false),
    }
}

/// How often a login under way is read.
const LOGIN_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Starts a login, says where to enter its code (on stderr), and reads it until it ends: the
/// ended login, printed; failing unless it completed.
fn login(
    c: &Client,
    app: &str,
    project: Option<String>,
    credential: Option<String>,
    description: &str,
) -> Value {
    let l = c.post(
        "/v1/logins",
        json!({"app": app, "project": project, "credential": credential, "description": description}),
    );
    let id = l["id"]
        .as_str()
        .unwrap_or_else(|| fail(format!("no login: {l}")));
    eprintln!(
        "towa: open {} and enter the code {}",
        l["verification_uri"].as_str().unwrap_or_default(),
        l["user_code"].as_str().unwrap_or_default()
    );
    eprintln!("towa: waiting for login {id} (it completes without this command too)");
    loop {
        let l = c.get(&format!("/v1/logins/{id}"));
        match l["state"].as_str() {
            Some(LOGIN_PENDING) => std::thread::sleep(LOGIN_POLL),
            Some(LOGIN_COMPLETED) => return l,
            _ => {
                println!("{}", serde_json::to_string_pretty(&l).unwrap());
                fail(format!(
                    "the login ended {}",
                    l["state"].as_str().unwrap_or("?")
                ));
            }
        }
    }
}

fn oauth_app(c: &Client, cmd: OauthAppCmd) -> Value {
    match cmd {
        OauthAppCmd::Put { name, file } => c.put(
            &format!("/v1/oauth-apps/{name}"),
            Some(read_resource(&file)),
        ),
        OauthAppCmd::List => c.get("/v1/oauth-apps"),
        OauthAppCmd::Show { name } => c.get(&format!("/v1/oauth-apps/{name}")),
        OauthAppCmd::Rm { name } => c.delete(&format!("/v1/oauth-apps/{name}"), false),
    }
}

fn source_client(c: &Client, cmd: SourceClientCmd) -> Value {
    match cmd {
        SourceClientCmd::Put {
            source,
            names,
            unix,
        } => c.put(
            &format!("/v1/source-clients/{source}"),
            Some(json!({"names": names, "unix": unix})),
        ),
        SourceClientCmd::Show { source } => c.get(&format!("/v1/source-clients/{source}")),
        SourceClientCmd::Rm { source } => c.delete(&format!("/v1/source-clients/{source}"), false),
    }
}

fn grant(c: &Client, cmd: GrantCmd) -> Value {
    match cmd {
        GrantCmd::Create {
            machine,
            hosts,
            ports,
            expires_in_secs,
        } => {
            let mut rule = json!({"hosts": hosts});
            if !ports.is_empty() {
                rule["ports"] = json!(ports);
            }
            c.post(
                &format!("/v1/machines/{machine}/egress/grants"),
                json!({"allow": [rule], "expires_ms": expires_in_secs.map(|s| now_ms() + s * 1000)}),
            )
        }
        GrantCmd::Rm { id } => c.delete(&format!("/v1/grants/{id}"), false),
    }
}

fn webhook(c: &Client, cmd: WebhookCmd) -> Value {
    match cmd {
        WebhookCmd::Create {
            project,
            url,
            kinds,
            description,
        } => c.post(
            &format!("/v1/projects/{project}/webhooks"),
            json!({"url": url, "kinds": kinds, "description": description}),
        ),
        WebhookCmd::List { project } => c.get(&format!("/v1/projects/{project}/webhooks")),
        WebhookCmd::Show { id } => c.get(&format!("/v1/webhooks/{id}")),
        WebhookCmd::Enable { id, off } => {
            c.patch(&format!("/v1/webhooks/{id}"), json!({"enabled": !off}))
        }
        WebhookCmd::Rm { id } => c.delete(&format!("/v1/webhooks/{id}"), false),
    }
}

fn file(c: &Client, cmd: FileCmd) -> Value {
    match cmd {
        FileCmd::Get { machine, path } => {
            let a = c.access(&machine, &[Op::Files]);
            runtime().block_on(data::get(a, path));
            // Written to stdout as it came: nothing more to print.
            Value::Null
        }
        FileCmd::Put {
            machine,
            path,
            mode,
            user,
        } => {
            let mode = u32::from_str_radix(&mode, 8).unwrap_or_else(|_| fail("--mode is octal"));
            let a = c.access(&machine, &[Op::Files]);
            json!({"size": runtime().block_on(data::put(a, path, mode, user))})
        }
        FileCmd::Stat { machine, path } => {
            let a = c.access(&machine, &[Op::Files]);
            runtime().block_on(data::stat(a, path))
        }
    }
}

fn lease(c: &Client, cmd: LeaseCmd) -> Value {
    match cmd {
        LeaseCmd::Create {
            machine,
            ttl_secs,
            note,
        } => c.post_unkeyed(
            &format!("/v1/machines/{machine}/leases"),
            json!({"ttl_secs": ttl_secs, "note": note}),
        ),
        LeaseCmd::List { machine } => c.get(&format!("/v1/machines/{machine}/leases")),
        LeaseCmd::Renew { id, ttl_secs } => c.put(
            &format!("/v1/leases/{id}"),
            Some(json!({"ttl_secs": ttl_secs})),
        ),
        LeaseCmd::Rm { id } => c.delete(&format!("/v1/leases/{id}"), false),
    }
}

/// Events so far, or with `follow` as they come (printed as each comes: null then).
fn events(c: &Client, after: Option<i64>, project: Option<String>, follow: bool) -> Value {
    if follow {
        c.follow(after, project);
        return Value::Null;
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
