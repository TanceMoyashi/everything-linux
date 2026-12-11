//! Line-delimited JSON protocol between CLI/MCP clients and the daemon
//! over a Unix domain socket.

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct Request {
    pub cmd: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub since: i64,
    #[serde(default)]
    pub kind: String,
}

fn default_limit() -> usize {
    50
}

#[derive(Debug, Serialize)]
pub struct ResultEntry {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    pub is_dir: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub total: usize,
    pub truncated: bool,
    pub took_ms: f64,
    pub results: Vec<ResultEntry>,
}

impl SearchResponse {
    pub fn error(msg: impl Into<String>) -> Self {
        SearchResponse {
            ok: false,
            error: Some(msg.into()),
            total: 0,
            truncated: false,
            took_ms: 0.0,
            results: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RecentResponse {
    pub ok: bool,
    pub total: usize,
    pub truncated: bool,
    pub took_ms: f64,
    pub results: Vec<crate::journal::Record>,
}

#[derive(Debug, Serialize)]
pub struct StatsResponse {
    pub ok: bool,
    pub version: String,
    pub entries: usize,
    pub journal_entries: usize,
    pub dirs_watched: usize,
    pub roots: Vec<String>,
    pub built_unix: i64,
    pub events_applied: u64,
    pub watch_overflow: bool,
    pub refreshing: bool,
    pub watcher_alive: bool,
    pub watch_failures: usize,
    pub uptime_secs: u64,
}
