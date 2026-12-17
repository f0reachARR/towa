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
mod term;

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
    runtime().block_on(async {
        let c = Client::new(&cli.url, cli.token, cli.key);
        let out = run(&c, cli.cmd).await;
        if !out.is_null() {
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        }
    });
}

/// What a command answers, to print; null for one that printed what it had already (or
/// nothing).
async fn run(c: &Client, cmd: Cmd) -> Value {
    match cmd {
        Cmd::Whoami => c.get("/v1/whoami").await,
        Cmd::File(cmd) => file(c, cmd).await,
        Cmd::Lease(cmd) => lease(c, cmd).await,
        Cmd::Operation { id } => c.get(&format!("/v1/operations/{id}")).await,
        Cmd::Events {
            after,
            project,
            follow,
        } => events(c, after, project, follow).await,
        cmd @ (Cmd::Exec { .. }
        | Cmd::Shell { .. }
        | Cmd::Attach { .. }
        | Cmd::Execs { .. }
        | Cmd::PortForward { .. }) => into_machine(c, cmd).await,
        cmd => resource(c, cmd).await,
    }
}

/// The commands on one kind of resource.
async fn resource(c: &Client, cmd: Cmd) -> Value {
    match cmd {
        Cmd::Principal(cmd) => principal(c, cmd).await,
        Cmd::Token(cmd) => token(c, cmd).await,
        Cmd::Project(cmd) => project(c, cmd).await,
        Cmd::Node(cmd) => node(c, cmd).await,
        Cmd::Registry(cmd) => registry(c, cmd).await,
        Cmd::Image(cmd) => image(c, cmd).await,
        Cmd::Template(cmd) => template(c, cmd).await,
        Cmd::Machine(cmd) => machine(c, cmd).await,
        Cmd::Egress(cmd) => egress(c, cmd).await,
        Cmd::Credential(cmd) => credential(c, cmd).await,
        Cmd::Grant(cmd) => grant(c, cmd).await,
        Cmd::Webhook(cmd) => webhook(c, cmd).await,
        Cmd::OauthApp(cmd) => oauth_app(c, cmd).await,
        Cmd::SourceClient(cmd) => source_client(c, cmd).await,
        _ => unreachable!("only the resources' commands come here"),
    }
}

/// The commands that go into a machine through its node's data plane.
async fn into_machine(c: &Client, cmd: Cmd) -> Value {
    match cmd {
        Cmd::Exec { machine, tty, argv } => {
            let a = c.access(&machine, &[Op::Exec]).await;
            data::run(a, data::start(&machine, argv, tty), tty).await
        }
        Cmd::Shell { machine, shell } => {
            if !data::stdin_is_terminal() {
                fail("shell needs a terminal; use exec for a command");
            }
            let a = c.access(&machine, &[Op::Exec]).await;
            data::run(a, data::start(&machine, vec![shell], true), true).await
        }
        Cmd::Attach {
            machine,
            exec,
            offset,
            stderr_offset,
            tty,
        } => {
            let a = c.access(&machine, &[Op::Exec]).await;
            let first = data::attach(&machine, &exec, offset, stderr_offset, tty);
            data::run(a, first, tty).await
        }
        Cmd::Execs { machine, running } => {
            let a = c.access(&machine, &[Op::Exec]).await;
            data::list(a, running).await
        }
        Cmd::PortForward { machine, mappings } => {
            let a = c.access(&machine, &[Op::Port]).await;
            port::forward(c.clone(), a, mappings).await
        }
        _ => unreachable!("only the data plane's commands come here"),
    }
}

async fn principal(c: &Client, cmd: PrincipalCmd) -> Value {
    match cmd {
        PrincipalCmd::Create {
            name,
            kind,
            operator,
        } => {
            c.post_unkeyed(
                "/v1/principals",
                json!({"name": name, "kind": spelled(kind), "operator": operator}),
            )
            .await
        }
        PrincipalCmd::Show { id } => c.get(&format!("/v1/principals/{id}")).await,
    }
}

async fn token(c: &Client, cmd: TokenCmd) -> Value {
    match cmd {
        TokenCmd::Create {
            scopes,
            projects,
            expires_in_secs,
            holder,
            description,
        } => {
            c.post_unkeyed(
                "/v1/tokens",
                json!({
                    "scopes": scopes.into_iter().map(spelled).collect::<Vec<_>>(),
                    "projects": if projects.is_empty() { Value::Null } else { json!(projects) },
                    "expires_in_secs": expires_in_secs,
                    "holder": holder,
                    "description": description,
                }),
            )
            .await
        }
        TokenCmd::List => c.get("/v1/tokens").await,
        TokenCmd::Revoke { id } => c.delete(&format!("/v1/tokens/{id}"), false).await,
    }
}

async fn project(c: &Client, cmd: ProjectCmd) -> Value {
    match cmd {
        ProjectCmd::Create { name } => c.post("/v1/projects", json!({"name": name})).await,
        ProjectCmd::List => c.get("/v1/projects").await,
        ProjectCmd::Show { project } => c.get(&format!("/v1/projects/{project}")).await,
        ProjectCmd::Member { project, principal, role } => {
            c.put(&format!("/v1/projects/{project}/members/{principal}"), Some(json!({"role": spelled(role)}))).await
        }
        ProjectCmd::Members { project } => c.get(&format!("/v1/projects/{project}/members")).await,
        ProjectCmd::DefaultProfile { project, profile } => c.patch(
            &format!("/v1/projects/{project}"),
            json!({"default_profile": if profile.is_empty() { Value::Null } else { json!(profile) }}),
        ).await,
        ProjectCmd::Allowed { project, profiles, rulesets, no_profiles, no_rulesets } => {
            let mut body = serde_json::Map::new();
            if no_profiles || !profiles.is_empty() {
                body.insert("allowed_profiles".into(), json!(profiles));
            }
            if no_rulesets || !rulesets.is_empty() {
                body.insert("allowed_rulesets".into(), json!(rulesets));
            }
            c.patch(&format!("/v1/projects/{project}"), Value::Object(body)).await
        }
    }
}

async fn node(c: &Client, cmd: NodeCmd) -> Value {
    match cmd {
        NodeCmd::Add { name, endpoint } => {
            c.post("/v1/nodes", json!({"name": name, "endpoint": endpoint}))
                .await
        }
        NodeCmd::List => c.get("/v1/nodes").await,
        NodeCmd::Show { id } => c.get(&format!("/v1/nodes/{id}")).await,
    }
}

async fn registry(c: &Client, cmd: RegistryCmd) -> Value {
    match cmd {
        RegistryCmd::Allow { host } => c.put(&format!("/v1/registries/{host}"), None).await,
        RegistryCmd::Disallow { host } => c.delete(&format!("/v1/registries/{host}"), false).await,
        RegistryCmd::List => c.get("/v1/registries").await,
    }
}

async fn image(c: &Client, cmd: ImageCmd) -> Value {
    match cmd {
        ImageCmd::Import {
            project,
            reference,
            name,
            user,
        } => {
            c.post(
                &format!("/v1/projects/{project}/images"),
                json!({"reference": reference, "name": name, "user": user}),
            )
            .await
        }
        ImageCmd::List { project } => c.get(&format!("/v1/projects/{project}/images")).await,
        ImageCmd::Show { id } => c.get(&format!("/v1/images/{id}")).await,
        ImageCmd::Rm { id } => c.delete(&format!("/v1/images/{id}"), true).await,
        ImageCmd::Tag {
            project,
            tag,
            image,
        } => {
            c.call(
                towa_client::reqwest::Method::PUT,
                &format!("/v1/projects/{project}/image-tags/{tag}"),
                Some(json!({"image": image})),
                true,
            )
            .await
        }
        ImageCmd::Untag { project, tag } => {
            c.delete(&format!("/v1/projects/{project}/image-tags/{tag}"), false)
                .await
        }
        ImageCmd::Tags { project } => c.get(&format!("/v1/projects/{project}/image-tags")).await,
    }
}

async fn template(c: &Client, cmd: TemplateCmd) -> Value {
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
                .await
        }
        TemplateCmd::List { project } => c.get(&format!("/v1/projects/{project}/templates")).await,
        TemplateCmd::Show { id } => c.get(&format!("/v1/templates/{id}")).await,
        TemplateCmd::Rm { id } => c.delete(&format!("/v1/templates/{id}"), false).await,
    }
}

async fn machine(c: &Client, cmd: MachineCmd) -> Value {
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
                .await
        }
        MachineCmd::List { project } => c.get(&format!("/v1/projects/{project}/machines")).await,
        MachineCmd::Show { id } => c.get(&format!("/v1/machines/{id}")).await,
        MachineCmd::Start { id } => {
            c.patch(
                &format!("/v1/machines/{id}"),
                json!({"desired_state": spelled(Desired::Running)}),
            )
            .await
        }
        MachineCmd::Stop { id } => {
            c.patch(
                &format!("/v1/machines/{id}"),
                json!({"desired_state": spelled(Desired::Stopped)}),
            )
            .await
        }
        MachineCmd::Suspend { id } => {
            c.patch(
                &format!("/v1/machines/{id}"),
                json!({"desired_state": spelled(Desired::Suspended)}),
            )
            .await
        }
        MachineCmd::Commit {
            id,
            name,
            tag,
            user,
        } => {
            c.post(
                &format!("/v1/machines/{id}/commit"),
                json!({"name": name, "tag": tag, "user": user}),
            )
            .await
        }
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
            c.patch(&format!("/v1/machines/{id}"), body).await
        }
        MachineCmd::Rm { id } => c.delete(&format!("/v1/machines/{id}"), false).await,
        MachineCmd::Egress { id } => c.get(&format!("/v1/machines/{id}/egress")).await,
        MachineCmd::SetEgress { id, egress } => {
            c.put(
                &format!("/v1/machines/{id}/egress"),
                Some(egress.json().unwrap_or_else(|| json!({}))),
            )
            .await
        }
        MachineCmd::Share {
            id,
            principals,
            project,
        } => {
            c.put(
                &format!("/v1/machines/{id}/shared-with"),
                Some(json!({"shared_with": args::shared_with(&principals, project)})),
            )
            .await
        }
    }
}

async fn egress(c: &Client, cmd: EgressCmd) -> Value {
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
            .await
        }
        EgressCmd::List { kind } => c.get(&format!("/v1/egress/{}", spelled(kind))).await,
        EgressCmd::Show { kind, name } => {
            c.get(&format!("/v1/egress/{}/{name}", spelled(kind))).await
        }
        EgressCmd::Rm { kind, name } => {
            c.delete(&format!("/v1/egress/{}/{name}", spelled(kind)), false)
                .await
        }
    }
}

async fn credential(c: &Client, cmd: CredentialCmd) -> Value {
    match cmd {
        CredentialCmd::Create {
            owner,
            source,
            reference,
            slot,
            project,
            description,
        } => {
            c.post(
                "/v1/credentials",
                json!({"owner": owner, "source": source, "ref": reference, "slot": slot,
                   "project": project, "description": description}),
            )
            .await
        }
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
            c.post("/v1/credentials", body).await
        }
        CredentialCmd::Login {
            app,
            project,
            credential,
            description,
        } => login(c, &app, project, credential, &description).await,
        CredentialCmd::List => c.get("/v1/credentials").await,
        CredentialCmd::Show { id } => c.get(&format!("/v1/credentials/{id}")).await,
        CredentialCmd::Revoke { id } => c.delete(&format!("/v1/credentials/{id}"), false).await,
    }
}

/// How often a login under way is read.
const LOGIN_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Starts a login, says where to enter its code (on stderr), and reads it until it ends: the
/// ended login, printed; failing unless it completed.
async fn login(
    c: &Client,
    app: &str,
    project: Option<String>,
    credential: Option<String>,
    description: &str,
) -> Value {
    let l = c.post(
        "/v1/logins",
        json!({"app": app, "project": project, "credential": credential, "description": description}),
    ).await;
    let id = l["id"]
        .as_str()
        .unwrap_or_else(|| fail(format!("no login: {l}")));
    // From the server (and the provider behind it): escaped for the terminal.
    eprintln!(
        "towa: open {} and enter the code {}",
        term::word(l["verification_uri"].as_str().unwrap_or_default()),
        term::word(l["user_code"].as_str().unwrap_or_default())
    );
    eprintln!(
        "towa: waiting for login {} (it completes without this command too)",
        term::word(id)
    );
    loop {
        let l = c.get(&format!("/v1/logins/{id}")).await;
        match l["state"].as_str() {
            Some(LOGIN_PENDING) => tokio::time::sleep(LOGIN_POLL).await,
            Some(LOGIN_COMPLETED) => return l,
            _ => {
                println!("{}", serde_json::to_string_pretty(&l).unwrap());
                fail(format!(
                    "the login ended {}",
                    term::word(l["state"].as_str().unwrap_or("?"))
                ));
            }
        }
    }
}

async fn oauth_app(c: &Client, cmd: OauthAppCmd) -> Value {
    match cmd {
        OauthAppCmd::Put { name, file } => {
            c.put(
                &format!("/v1/oauth-apps/{name}"),
                Some(read_resource(&file)),
            )
            .await
        }
        OauthAppCmd::List => c.get("/v1/oauth-apps").await,
        OauthAppCmd::Show { name } => c.get(&format!("/v1/oauth-apps/{name}")).await,
        OauthAppCmd::Rm { name } => c.delete(&format!("/v1/oauth-apps/{name}"), false).await,
    }
}

async fn source_client(c: &Client, cmd: SourceClientCmd) -> Value {
    match cmd {
        SourceClientCmd::Put {
            source,
            names,
            unix,
        } => {
            c.put(
                &format!("/v1/source-clients/{source}"),
                Some(json!({"names": names, "unix": unix})),
            )
            .await
        }
        SourceClientCmd::Show { source } => c.get(&format!("/v1/source-clients/{source}")).await,
        SourceClientCmd::Rm { source } => {
            c.delete(&format!("/v1/source-clients/{source}"), false)
                .await
        }
    }
}

async fn grant(c: &Client, cmd: GrantCmd) -> Value {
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
            ).await
        }
        GrantCmd::Rm { id } => c.delete(&format!("/v1/grants/{id}"), false).await,
    }
}

async fn webhook(c: &Client, cmd: WebhookCmd) -> Value {
    match cmd {
        WebhookCmd::Create {
            project,
            url,
            kinds,
            description,
        } => {
            c.post(
                &format!("/v1/projects/{project}/webhooks"),
                json!({"url": url, "kinds": kinds, "description": description}),
            )
            .await
        }
        WebhookCmd::List { project } => c.get(&format!("/v1/projects/{project}/webhooks")).await,
        WebhookCmd::Show { id } => c.get(&format!("/v1/webhooks/{id}")).await,
        WebhookCmd::Enable { id, off } => {
            c.patch(&format!("/v1/webhooks/{id}"), json!({"enabled": !off}))
                .await
        }
        WebhookCmd::Rm { id } => c.delete(&format!("/v1/webhooks/{id}"), false).await,
    }
}

async fn file(c: &Client, cmd: FileCmd) -> Value {
    match cmd {
        FileCmd::Get { machine, path } => {
            let a = c.access(&machine, &[Op::Files]).await;
            data::get(a, path).await;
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
            let a = c.access(&machine, &[Op::Files]).await;
            json!({"size": data::put(a, path, mode, user).await})
        }
        FileCmd::Stat { machine, path } => {
            let a = c.access(&machine, &[Op::Files]).await;
            data::stat(a, path).await
        }
    }
}

async fn lease(c: &Client, cmd: LeaseCmd) -> Value {
    match cmd {
        LeaseCmd::Create {
            machine,
            ttl_secs,
            note,
        } => {
            c.post_unkeyed(
                &format!("/v1/machines/{machine}/leases"),
                json!({"ttl_secs": ttl_secs, "note": note}),
            )
            .await
        }
        LeaseCmd::List { machine } => c.get(&format!("/v1/machines/{machine}/leases")).await,
        LeaseCmd::Renew { id, ttl_secs } => {
            c.put(
                &format!("/v1/leases/{id}"),
                Some(json!({"ttl_secs": ttl_secs})),
            )
            .await
        }
        LeaseCmd::Rm { id } => c.delete(&format!("/v1/leases/{id}"), false).await,
    }
}

/// Events so far, or with `follow` as they come (printed as each comes: null then).
async fn events(c: &Client, after: Option<i64>, project: Option<String>, follow: bool) -> Value {
    if follow {
        c.follow(after, project).await;
        return Value::Null;
    }
    let mut q = vec![];
    if let Some(a) = after {
        q.push(format!("after={a}"));
    }
    if let Some(p) = project {
        q.push(format!("project={p}"));
    }
    c.get(&format!("/v1/events?{}", q.join("&"))).await
}
