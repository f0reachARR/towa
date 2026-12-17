//! The tools' parameters, as the model sees them (their doc comments are the descriptions).

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
pub struct GetMachine {
    /// The machine's ID.
    pub machine: String,
    /// Wait up to this long (at most 600) for observed.phase to be desired_state (or for
    /// observed.error) before answering; omitted or 0, answer at once.
    pub wait_secs: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct EgressStatus {
    /// The machine's ID.
    pub machine: String,
    /// The `cursor` of an earlier answer: only what happened since. Without it, the latest.
    pub after: Option<i64>,
}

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
    /// Wait up to this long (at most 600) for the machine to be running (observed.phase
    /// running, or observed.error) before answering; omitted or 0, answer once it is made.
    pub wait_secs: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SetState {
    /// The machine's ID.
    pub machine: String,
    pub state: Desired,
    /// Wait up to this long (at most 600) for observed.phase to be the state (or for
    /// observed.error) before answering; omitted or 0, answer at once.
    pub wait_secs: Option<u64>,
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
    /// Permission bits (as a number, 420 for 0644); omitted, a new file is 0644 and a file
    /// replaced keeps its own.
    pub mode: Option<u32>,
    /// The file's owner; the image's default user (as for exec) when omitted.
    pub user: Option<String>,
}

#[derive(Serialize)]
pub struct FileContent {
    pub content: String,
    pub encoding: Encoding,
    /// Where the next byte is, when there is more.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
}
