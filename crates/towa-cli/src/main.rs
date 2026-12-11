//! towa: the minimal CLI. It only calls the API; answers are printed as
//! JSON.
//!
//! TOWA_URL and TOWA_TOKEN (or --url and --token) say where and as whom.
//! exec, shell, attach and file get a token from towa-api, then talk to the
//! machine's node directly.

mod args;
mod client;
mod data;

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
