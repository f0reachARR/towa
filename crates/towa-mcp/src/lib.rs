//! towa-mcp: MCP for AI agents that use towa's machines (docs/design/mcp.md).
//!
//! A Streamable HTTP server whose tools call towa-api and the nodes' data plane with the
//! token the MCP client sends on each request. towa-mcp holds no authority of its own (what a
//! caller may do is what its token may do) and keeps nothing between calls but its connections
//! to the nodes.

pub mod api;
pub mod data;
pub mod params;
mod wait;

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
use serde::Serialize;
use serde_json::{Value, json};

use api::{Api, Refused};
pub use params::*;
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
    channels: data::Channels,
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

/// Compact: the model reads JSON as well without the indentation, which only costs tokens.
fn json_result(v: &impl Serialize) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string(v).unwrap_or_default(),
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

/// The events egress_status shows: a machine's refusals, and grants made, in effect, expired
/// or revoked (towa-api's `machine.egress_*` and `egress.denials_*` kinds).
const EGRESS_EVENT_PREFIXES: &[&str] = &["machine.egress_", "egress.denials_"];
const EGRESS_EVENTS: usize = 200;

impl Towa {
    pub fn new(api_url: &str) -> Towa {
        Towa {
            api: Api::new(api_url),
            channels: data::Channels::default(),
            tool_router: Self::tool_router(),
        }
    }

    /// A machine's answer (`r`), read again with `token` until it settles if `secs` asks for a
    /// wait (`wait::machine`).
    async fn settled(
        &self,
        token: &str,
        r: Result<Value, Refused>,
        secs: Option<u64>,
    ) -> Result<CallToolResult, ErrorData> {
        let secs = secs.unwrap_or(0).min(MAX_WAIT_SECS);
        let m = match r {
            Ok(m) if secs > 0 => m,
            r => return reply(r),
        };
        let Some(id) = m["id"].as_str().map(str::to_owned) else {
            return reply(Ok(m));
        };
        let id = take!(seg(&id)).to_owned();
        reply(Ok(wait::machine(
            &self.api,
            token,
            &id,
            m,
            Duration::from_secs(secs),
        )
        .await))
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
        description = "One machine: its desired state, what the node observed (observed.phase is running once it can run commands), its egress and conditions. With wait_secs, answers once observed.phase is the desired state (or observed.error says why not), or when the wait ends."
    )]
    async fn get_machine(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<GetMachine>,
    ) -> Result<CallToolResult, ErrorData> {
        let token = bearer(&parts)?;
        let path = format!("/v1/machines/{}", take!(seg(&p.machine)));
        let r = self.api.get(&token, &path).await;
        self.settled(&token, r, p.wait_secs).await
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
        let mut path = format!("/v1/events?machine={id}&limit={EGRESS_EVENTS}");
        if let Some(a) = p.after {
            path.push_str(&format!("&after={a}"));
        }
        // Both at once.
        let egress_path = format!("/v1/machines/{id}/egress");
        let (egress, events) = tokio::join!(
            self.api.get(&token, &egress_path),
            self.api.get(&token, &path)
        );
        let (egress, events) = match (egress, events) {
            (Ok(g), Ok(e)) => (g, e),
            (Err(e), _) | (_, Err(e)) => return Ok(refused(e)),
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
        description = "Creates a machine from a template. It starts running: give wait_secs (60 is ample) to answer once observed.phase is running and exec can be used; without it, wait with get_machine's wait_secs."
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
        let token = bearer(&parts)?;
        let r = self
            .api
            .call(&token, Method::POST, &path, Some(body), true)
            .await;
        self.settled(&token, r, p.wait_secs).await
    }

    #[tool(
        description = "Sets a machine's desired state: running, stopped, or suspended (memory kept, resumed on running). With wait_secs, answers once observed.phase is that state (or observed.error says why not), or when the wait ends."
    )]
    async fn set_machine_state(
        &self,
        Extension(parts): Extension<http::request::Parts>,
        Parameters(p): Parameters<SetState>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = format!("/v1/machines/{}", take!(seg(&p.machine)));
        let token = bearer(&parts)?;
        let body = Some(json!({"desired_state": p.state}));
        let r = self
            .api
            .call(&token, Method::PATCH, &path, body, false)
            .await;
        self.settled(&token, r, p.wait_secs).await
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
        let access = match self.api.access(&bearer(&parts)?, &machine, Op::Exec).await {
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
                &self.channels,
                &access,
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
        let access = match self.api.access(&bearer(&parts)?, &machine, Op::Exec).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        Ok(
            match data::exec(
                &self.channels,
                &access,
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
        let access = match self.api.access(&bearer(&parts)?, &machine, Op::Exec).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        Ok(
            match data::list_execs(&self.channels, &access, p.running.unwrap_or(false)).await {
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
        let access = match self.api.access(&bearer(&parts)?, &machine, Op::Files).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        let offset = p.offset.unwrap_or(0);
        let limit = p
            .max_bytes
            .unwrap_or(DEFAULT_READ_BYTES)
            .clamp(1, MAX_READ_BYTES);
        Ok(
            match data::read_file(&self.channels, &access, &p.path, offset, limit).await {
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
        description = "Writes a file in a running machine, replacing it whole. It belongs to the image's default user (the one exec runs as) unless user is given, with the mode given, else 0644 for a new file and its own mode for a file replaced."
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
        let access = match self.api.access(&bearer(&parts)?, &machine, Op::Files).await {
            Ok(a) => a,
            Err(e) => return Ok(refused(e)),
        };
        Ok(
            match data::write_file(
                &self.channels,
                &access,
                towa_client::data::Header {
                    path: p.path,
                    mode: p.mode.unwrap_or(0),
                    user: p.user.unwrap_or_default(),
                },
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
                 template with create_machine (with wait_secs, it answers once the machine \
                 runs), then use exec, read_file and write_file. Long commands go on after \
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
