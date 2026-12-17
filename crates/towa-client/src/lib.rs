//! towa's API and the nodes' data plane, as the CLI and towa-mcp call them: the API call with
//! its Idempotency-Key, a machine's access (`/connect`), and the data plane's exec, listing and
//! files. What each caller does around them (the CLI's terminal, towa-mcp's limits and waits)
//! stays with it.

pub mod api;
pub mod data;

pub use reqwest;
