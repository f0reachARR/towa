//! towa-mcp: MCP for AI agents that use towa's machines (docs/design/mcp.md).
//!
//! A Streamable HTTP server whose tools call towa-api and the nodes' data plane with the
//! token the MCP client sends on each request. towa-mcp holds no authority and no state of its
//! own: what a caller may do is what its token may do.

pub mod api;
pub mod data;

use std::collections::HashMap;
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use base64::Engine;
use reqwest::Method;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use api::{Api, Refused};
use towa_node_proto::data_token::Op;

/// The path the MCP endpoint is served at.
pub const PATH: &str = "/mcp";

const DEFAULT_WAIT_SECS: u64 = 60;
const MAX_WAIT_SECS: u64 = 600;
const DEFAULT_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const DEFAULT_READ_BYTES: usize = 256 * 1024;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
/// The largest request towa-mcp takes (a file written whole, in base64).
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

/// How a file's content is spelled in a tool's input or output.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    #[default]
    Utf8,
    Base64,
}

/// A machine's desired state, as towa-api spells it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Desired {
    Running,
    Stopped,
    Suspended,
}

#[derive(Clone)]
pub struct Settings {
    /// towa-api's base URL, `http://127.0.0.1:8080`.
    pub api_url: String,
    /// The `Host` values accepted (rmcp refuses others, against DNS rebinding).
    pub allowed_hosts: Vec<String>,
}

#[derive(Clone)]
pub struct Towa {
    api: Api,
    tool_router: ToolRouter<Self>,
}

fn bearer(parts: &http::request::Parts) -> Result<String, ErrorData> {
    parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
        .ok_or_else(|| ErrorData::invalid_request("no bearer token", None))
}

fn json_result(v: &impl Serialize) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string_pretty(v).unwrap_or_default(),
    )])
}

fn refused(r: Refused) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(r.to_string())])
}

fn failed(what: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(what.to_string())])
}

/// A path segment from the model: letters, digits, `.`, `_` and `-` only (not `.` or `..`),
/// so that no spelling reaches another route once a URL parser reads it.
#[allow(clippy::result_large_err)] // the error is the tool's answer itself
fn seg(s: &str) -> Result<&str, CallToolResult> {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(s)
    } else {
        Err(failed(format!("not an ID or name: {s:?}")))
    }
}

/// The value, or the tool's answer that explains why there is none: a mistake in the input
/// is reported to the model, which can correct it.
macro_rules! take {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Ok(e),
        }
    };
}

fn reply(r: Result<Value, Refused>) -> Result<CallToolResult, ErrorData> {
    Ok(match r {
        Ok(v) => json_result(&v),
        Err(e) => refused(e),
    })
}

#[derive(Deserialize, JsonSchema)]
pub struct ProjectParam {
    /// The project's ID or name.
    pub project: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct MachineParam {
    /// The machine's ID.
    pub machine: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct EgressStatus {
    /// The machine's ID.
    pub machine: String,
    /// The `cursor` of an earlier answer: only what happened since. Without it, the latest.
    pub after: Option<i64>,
}

/// The events egress_status shows: a machine's refusals, and grants made, in effect, expired
/// or revoked (towa-api's `machine.egress_*` and `egress.denials_*` kinds).
const EGRESS_EVENT_PREFIXES: &[&str] = &["machine.egress_", "egress.denials_"];
const EGRESS_EVENTS: usize = 200;

#[derive(Deserialize, JsonSchema)]
pub struct CreateMachine {
    /// The project's ID or name.
    pub project: String,
    /// The template's ID or name: the image, runtime class and size.
    pub template: String,
    /// A name for the machine, unique in the project.
    pub name: Option<String>,
    /// The machine's egress (profile, rulesets, credentials by slot), as towa-api takes it;
    /// omitted, the project's defaults.
    pub egress: Option<Value>,
    /// Who else may operate it: principals (IDs or names), or "project" for everyone in the
    /// project. Omitted or empty, it is personal (the caller's principal alone, which may
    /// bind its own credentials). A machine made with a machine's token follows its root's
    /// and takes none.
    pub shared_with: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SetState {
    /// The machine's ID.
    pub machine: String,
    pub state: Desired,
}

#[derive(Deserialize, JsonSchema)]
pub struct Commit {
    /// The machine's ID. It must be stopped.
    pub machine: String,
    /// A name for the new image.
    pub name: Option<String>,
    /// A tag of the project to point at the new image once it is ready.
    pub tag: Option<String>,
    /// The new image's default user for exec and file writes (name, uid, name:group or
    /// uid:gid), in place of the machine's image's.
    pub user: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Exec {
    /// The machine's ID.
    pub machine: String,
    /// A command line for `sh -c`. Give this or argv.
    pub command: Option<String>,
    /// The program and its arguments, without a shell. Give this or command.
    pub argv: Option<Vec<String>>,
    /// Working directory; the user's home when omitted.
    pub cwd: Option<String>,
    /// More environment variables.
    pub env: Option<HashMap<String, String>>,
    /// The user to run as; the image's default when omitted.
    pub user: Option<String>,
    /// Text for standard input, which is then closed.
    pub stdin: Option<String>,
    /// How long to wait for it to exit (default 60, at most 600). An exec still running then
    /// goes on in the machine; read on with exec_output.
    pub wait_secs: Option<u64>,
    /// The most bytes of each output stream to return, its last ones (default 32768, at most
    /// 1048576).
    pub max_output_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ExecOutput {
    /// The machine's ID.
    pub machine: String,
    /// What exec answered as exec_id.
    pub exec_id: String,
    /// Read standard output from here (what exec or exec_output answered as stdout.offset).
    pub stdout_offset: u64,
    /// Read standard error from here.
    pub stderr_offset: u64,
    /// How long to wait for it to exit (default 60, at most 600).
    pub wait_secs: Option<u64>,
    /// The most bytes of each stream to return (default 32768, at most 1048576).
    pub max_output_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListExecs {
    /// The machine's ID.
    pub machine: String,
    /// Only the execs still running.
    pub running: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReadFile {
    /// The machine's ID.
    pub machine: String,
    /// An absolute path.
    pub path: String,
    /// Where to start reading.
    pub offset: Option<u64>,
    /// The most bytes to return (default 262144, at most 4194304).
    pub max_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WriteFile {
    /// The machine's ID.
    pub machine: String,
    /// An absolute path; its directory must exist. The file is replaced whole.
    pub path: String,
    pub content: String,
    /// How content is spelled (default utf8).
    pub encoding: Option<Encoding>,
    /// Permission bits, 0644 when omitted (as a number, 420 for 0644).
    pub mode: Option<u32>,
    /// The file's owner; the image's default user (as for exec) when omitted.
    pub user: Option<String>,
}

#[derive(Serialize)]
struct FileContent {
    content: String,
    encoding: Encoding,
    /// Where the next byte is, when there is more.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<u64>,
}

impl Towa {
    pub fn new(api_url: &str) -> Towa {
        Towa {
            api: Api::new(api_url),
            tool_router: Self::tool_router(),
        }
    }

    /// A data plane token for one machine, for the caller's token.
    async fn access(&self, token: &str, machine: &str, op: Op) -> Result<data::Access, Refused> {
        let v = self
            .api
            .call(
                token,
                Method::POST,
                &format!("/v1/machines/{machine}/connect"),
                Some(json!({"ops": [op.as_str()]})),
                false,
            )
            .await?;
        Ok(data::Access {
            endpoint: v["endpoint"].as_str().unwrap_or_default().to_owned(),
            token: v["token"].as_str().unwrap_or_default().to_owned(),
        })
    }
}

fn wait(secs: Option<u64>) -> Duration {
    Duration::from_secs(secs.unwrap_or(DEFAULT_WAIT_SECS).min(MAX_WAIT_SECS))
}

fn output_limit(n: Option<usize>) -> usize {
    n.unwrap_or(DEFAULT_OUTPUT_BYTES).clamp(1, MAX_OUTPUT_BYTES)
}

#[tool_router]
impl Towa {
    #[tool(description = "The projects the token reaches.")]
    async fn list_projects(
        &self,
        Extension(parts): Extension<http::request::Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        reply(self.api.get(&bearer(&parts)?, "/v1/projects").await)
    }

    #[tool(
        description = "A project's templates: what a machine can be made from (image, runtime class such as firecracker or gvisor, size)."
    )]
    async fn list_templates(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<ProjectParam>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/projects/{}/templates", take!(seg(&p.project)));
        reply(self.api.get(&bearer(&parts)?, &path).await)
    }

    #[tool(description = "A project's images and their tags.")]
    async fn list_images(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<ProjectParam>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/projects/{}/images", take!(seg(&p.project)));
        reply(self.api.get(&bearer(&parts)?, &path).await)
    }

    #[tool(description = "A project's machines.")]
    async fn list_machines(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<ProjectParam>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/projects/{}/machines", take!(seg(&p.project)));
        reply(self.api.get(&bearer(&parts)?, &path).await)
    }

    #[tool(
        description = "One machine: its desired state, what the node observed (observed.phase is running once it can run commands), its egress and conditions."
    )]
    async fn get_machine(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<MachineParam>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/machines/{}", take!(seg(&p.machine)));
        reply(self.api.get(&bearer(&parts)?, &path).await)
    }

    #[tool(
        description = "A machine's network egress: the grants it has (applied: in effect, so a retry passes; expired), and the latest refusals and grant events (data.grantable: a grant can let it through; ask whoever approves access for the host and port). Pass the answer's cursor as after to see only what happened since."
    )]
    async fn egress_status(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<EgressStatus>,
    ) -> Result<CallToolResult, ErrorData> {
        let token = bearer(&parts)?;
        let id = take!(seg(&p.machine));
        let egress = match self
            .api
            .get(&token, &format!("/v1/machines/{id}/egress"))
            .await
        {
            Ok(v) => v,
            Err(e) => return Ok(refused(e)),
        };
        let mut path = format!("/v1/events?machine={id}&limit={EGRESS_EVENTS}");
        if let Some(a) = p.after {
            path.push_str(&format!("&after={a}"));
        }
        let events = match self.api.get(&token, &path).await {
            Ok(v) => v,
            Err(e) => return Ok(refused(e)),
        };
        let picked: Vec<&Value> = events["events"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|e| {
                        e["kind"]
                            .as_str()
                            .is_some_and(|k| EGRESS_EVENT_PREFIXES.iter().any(|p| k.starts_with(p)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(json_result(&json!({
            "network": egress["network"],
            "grants": egress["grants"],
            "rulesets": egress["effective"]["rulesets"],
            "events": picked,
            "cursor": events["cursor"],
        })))
    }

    #[tool(
        description = "Creates a machine from a template. It starts running; poll get_machine until observed.phase is running before exec."
    )]
    async fn create_machine(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<CreateMachine>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut body = json!({"template": p.template});
        if let Some(n) = p.name {
            body["name"] = json!(n);
        }
        if let Some(e) = p.egress {
            body["egress"] = e;
        }
        // An empty list is personal, as omitted; omitted, a machine's token may make one too.
        if let Some(l) = p.shared_with.filter(|l| !l.is_empty()) {
            body["shared_with"] = json!(l);
        }
        let path = format!("/v1/projects/{}/machines", take!(seg(&p.project)));
        reply(
            self.api
                .call(&bearer(&parts)?, Method::POST, &path, Some(body), true)
                .await,
        )
    }

    #[tool(
        description = "Sets a machine's desired state: running, stopped, or suspended (memory kept, resumed on running)."
    )]
    async fn set_machine_state(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<SetState>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/machines/{}", take!(seg(&p.machine)));
        reply(
            self.api
                .call(
                    &bearer(&parts)?,
                    Method::PATCH,
                    &path,
                    Some(json!({"desired_state": p.state})),
                    false,
                )
                .await,
        )
    }

    #[tool(description = "Deletes a machine and its disk.")]
    async fn delete_machine(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<MachineParam>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/machines/{}", take!(seg(&p.machine)));
        reply(
            self.api
                .call(&bearer(&parts)?, Method::DELETE, &path, None, false)
                .await,
        )
    }

    #[tool(
        description = "Saves a stopped machine's disk as a new image, optionally pointing a tag at it. The machine stays stopped until the image is ready."
    )]
    async fn commit_machine(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<Commit>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut body = json!({});
        if let Some(n) = p.name {
            body["name"] = json!(n);
        }
        if let Some(t) = p.tag {
            body["tag"] = json!(t);
        }
        if let Some(u) = p.user {
            body["user"] = json!(u);
        }
        let path = format!("/v1/machines/{}/commit", take!(seg(&p.machine)));
        reply(
            self.api
                .call(&bearer(&parts)?, Method::POST, &path, Some(body), true)
                .await,
        )
    }

    #[tool(
        description = "Runs a command in a running machine and returns its exit status and output (the last bytes of each stream). A command still running when the wait ends goes on in the machine: read on with exec_output and the offsets returned."
    )]
    async fn exec(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<Exec>,
    ) -> Result<CallToolResult, ErrorData> {
        let argv = match (p.command, p.argv) {
            (Some(c), None) => vec!["sh".into(), "-c".into(), c],
            (None, Some(a)) if !a.is_empty() => a,
            _ => {
                return Ok(failed(
                    "give command (a line for sh -c) or argv (not empty), not both",
                ));
            }
        };
        let machine = take!(seg(&p.machine)).to_owned();
        let access = match self.access(&bearer(&parts)?, &machine, Op::Exec).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        let run = data::Run {
            argv,
            env: p.env.unwrap_or_default(),
            cwd: p.cwd.unwrap_or_default(),
            user: p.user.unwrap_or_default(),
            stdin: p.stdin.map(String::into_bytes),
        };
        Ok(
            match data::exec(
                &access,
                &machine,
                Ok(run),
                wait(p.wait_secs),
                output_limit(p.max_output_bytes),
            )
            .await
            {
                Ok(r) => json_result(&r),
                Err(e) => failed(e),
            },
        )
    }

    #[tool(
        description = "Reads on from an exec (one still running, or finished while the machine keeps its output), from the offsets exec or exec_output returned, until it exits or the wait ends."
    )]
    async fn exec_output(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<ExecOutput>,
    ) -> Result<CallToolResult, ErrorData> {
        let machine = take!(seg(&p.machine)).to_owned();
        let access = match self.access(&bearer(&parts)?, &machine, Op::Exec).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        Ok(
            match data::exec(
                &access,
                &machine,
                Err((p.exec_id, p.stdout_offset, p.stderr_offset)),
                wait(p.wait_secs),
                output_limit(p.max_output_bytes),
            )
            .await
            {
                Ok(r) => json_result(&r),
                Err(e) => failed(e),
            },
        )
    }

    #[tool(
        description = "Lists a running machine's execs, the newest first: those running and the finished ones it still keeps (until it stops), whoever started them. Each has its exec_id, argv, state, exit status, and where its output ends now (stdout_end, stderr_end) for exec_output."
    )]
    async fn list_execs(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<ListExecs>,
    ) -> Result<CallToolResult, ErrorData> {
        let machine = take!(seg(&p.machine)).to_owned();
        let access = match self.access(&bearer(&parts)?, &machine, Op::Exec).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        Ok(
            match data::list_execs(&access, &machine, p.running.unwrap_or(false)).await {
                Ok(execs) => json_result(&json!({ "execs": execs })),
                Err(e) => failed(e),
            },
        )
    }

    #[tool(
        description = "Reads a file in a running machine: UTF-8 text as is, anything else in base64. next_offset is there when the file goes on."
    )]
    async fn read_file(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<ReadFile>,
    ) -> Result<CallToolResult, ErrorData> {
        let machine = take!(seg(&p.machine)).to_owned();
        let access = match self.access(&bearer(&parts)?, &machine, Op::Files).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        let offset = p.offset.unwrap_or(0);
        let limit = p
            .max_bytes
            .unwrap_or(DEFAULT_READ_BYTES)
            .clamp(1, MAX_READ_BYTES);
        Ok(
            match data::read_file(&access, &machine, &p.path, offset, limit).await {
                Ok((mut bytes, mut more)) => {
                    // A character cut at the end of the page goes to the next one.
                    if more
                        && let Err(e) = std::str::from_utf8(&bytes)
                        && e.error_len().is_none()
                        && e.valid_up_to() > 0
                    {
                        bytes.truncate(e.valid_up_to());
                        more = true;
                    }
                    let next_offset = more.then_some(offset + bytes.len() as u64);
                    let file = match String::from_utf8(bytes) {
                        Ok(text) => FileContent {
                            content: text,
                            encoding: Encoding::Utf8,
                            next_offset,
                        },
                        Err(e) => FileContent {
                            content: base64::engine::general_purpose::STANDARD
                                .encode(e.into_bytes()),
                            encoding: Encoding::Base64,
                            next_offset,
                        },
                    };
                    json_result(&file)
                }
                Err(e) => failed(e),
            },
        )
    }

    #[tool(
        description = "Writes a file in a running machine, replacing it whole. It belongs to the image's default user (the one exec runs as) unless user is given, with mode 0644 unless mode is given."
    )]
    async fn write_file(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<WriteFile>,
    ) -> Result<CallToolResult, ErrorData> {
        let data = match p.encoding.unwrap_or_default() {
            Encoding::Utf8 => p.content.into_bytes(),
            Encoding::Base64 => take!(
                base64::engine::general_purpose::STANDARD
                    .decode(p.content)
                    .map_err(|e| failed(format!("content is not base64: {e}")))
            ),
        };
        let machine = take!(seg(&p.machine)).to_owned();
        let access = match self.access(&bearer(&parts)?, &machine, Op::Files).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        Ok(
            match data::write_file(
                &access,
                &machine,
                &p.path,
                p.mode.unwrap_or(0),
                p.user.as_deref().unwrap_or_default(),
                data,
            )
            .await
            {
                Ok(size) => json_result(&json!({"size": size})),
                Err(e) => failed(e),
            },
        )
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Towa {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("towa-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Machines (Firecracker VMs and gVisor sandboxes) from towa. Make one from a \
                 template with create_machine, wait until get_machine shows observed.phase \
                 running, then use exec, read_file and write_file. Long commands go on after \
                 exec returns; read on with exec_output, and find them again with list_execs.",
            )
    }
}

/// Refuses a request without a bearer token before MCP sees it, so that a client learns it
/// must authenticate (towa-api checks the token itself on every call).
async fn require_bearer(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let has = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Bearer ") && v.len() > "Bearer ".len());
    if has {
        return next.run(req).await;
    }
    let mut r = axum::response::IntoResponse::into_response((
        StatusCode::UNAUTHORIZED,
        "a towa token is required (Authorization: Bearer)",
    ));
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

/// Without sessions: towa-mcp keeps nothing between requests, and a session would let one who
/// learns its ID read its recent answers back.
pub fn router(settings: &Settings) -> axum::Router {
    let towa = Towa::new(&settings.api_url);
    let service = StreamableHttpService::new(
        move || Ok(towa.clone()),
        std::sync::Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_allowed_hosts(settings.allowed_hosts.clone())
            .enforce_origin_validation()
            .with_max_request_body_bytes(MAX_REQUEST_BYTES),
    );
    axum::Router::new()
        .route_service(PATH, service)
        .layer(axum::middleware::from_fn(require_bearer))
}
