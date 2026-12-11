//! MCP server over stdio (JSON-RPC), exposing the daemon's search as
//! tools for AI agents. Hand-rolled like fastsh-linux: the protocol
//! surface we need is tiny.

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::client;
use crate::paths;

const MAX_RECENT_HOURS: u64 = 100 * 365 * 24;

pub fn run_mcp() -> i32 {
    let socket = paths::default_socket();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(_) => return 1,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                // JSON-RPC parse error: id is unknowable, hence null.
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {}", e) }
                });
                let _ = writeln!(output, "{}", resp);
                let _ = output.flush();
                continue;
            }
        };
        if let Some(resp) = handle(&msg, &socket) {
            let _ = writeln!(output, "{}", serde_json::to_string(&resp).unwrap());
            let _ = output.flush();
        }
    }
}

fn handle(msg: &Value, socket: &PathBuf) -> Option<Value> {
    let id = msg.get("id").cloned();
    if !msg.is_object() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": { "code": -32600, "message": "invalid request: not a JSON object" }
        }));
    }
    match msg.get("jsonrpc") {
        Some(v) if v.as_str() == Some("2.0") => {}
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": "invalid request: jsonrpc must be \"2.0\"" }
            }));
        }
    }
    let method = match msg["method"].as_str() {
        Some(m) => m,
        None => {
            // A request object without a method is an Invalid
            // Request, answered with the request id or null. (Real
            // notifications carry a method, so they never land here.)
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": "invalid request: method must be a string" }
            }));
        }
    };
    match method {
        "initialize" => id.map(|id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "tutto",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })
        }),
        "ping" => id.map(|id| json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        "tools/list" => id.map(|id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_defs() }
            })
        }),
        "tools/call" => {
            let id = id?;
            let name = msg["params"]["name"].as_str().unwrap_or("");
            // An explicitly present `arguments` must be an object
            // (null included); an absent one is fine and means {}.
            if let Some(a) = msg["params"].get("arguments") {
                if !a.is_object() {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": "arguments must be an object" }
                    }));
                }
            }
            let args = msg["params"]["arguments"].clone();
            match call_tool(name, &args, socket) {
                Ok(result) => Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
                Err(message) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": message }
                })),
            }
        }
        _ => {
            // Notifications and unknown methods without an id: ignore.
            id.map(|id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("unknown method: {}", method) }
                })
            })
        }
    }
}

fn tool_defs() -> Value {
    json!([
        {
            "name": "search",
            "description": "Instant filename search over a resident index (inotify-fresh). Terms are space-separated AND substrings of the full path; ext:rs filters by extension; \"quoted phrases\" are allowed. Results are digested: total count plus a capped list with size and mtime.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "default": 50 },
                    "regex": { "type": "boolean", "default": false }
                },
                "required": ["query"]
            }
        },
        {
            "name": "recent",
            "description": "List recently observed filesystem changes, newest first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "hours": {
                        "type": "number", "minimum": 0, "maximum": MAX_RECENT_HOURS, "default": 24
                    },
                    "kind": { "type": "string" },
                    "path": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 1000, "default": 50 }
                }
            }
        },
        {
            "name": "stats",
            "description": "Index statistics: entry and journal counts, watched directories, roots, freshness state.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

/// Ok = CallToolResult; Err = JSON-RPC invalid-params message
/// (unknown tool, wrong argument types). Daemon-side failures are
/// tool results with isError, not protocol errors.
fn call_tool(name: &str, args: &Value, socket: &PathBuf) -> Result<Value, String> {
    if !args.is_null() && !args.is_object() {
        return Err("arguments must be an object".to_string());
    }
    let req = match name {
        "search" => {
            let q = match args["query"].as_str() {
                Some(q) => q,
                None => return Err("search: 'query' must be a string".to_string()),
            };
            let limit = match args.get("limit") {
                None => 50,
                Some(v) => match v.as_u64() {
                    Some(n) if n <= 1000 => n,
                    _ => return Err("search: 'limit' must be an integer in 0..=1000".to_string()),
                },
            };
            let regex = match args.get("regex") {
                None => false,
                Some(v) => match v.as_bool() {
                    Some(b) => b,
                    None => return Err("search: 'regex' must be a boolean".to_string()),
                },
            };
            json!({
                "cmd": "search",
                "query": q,
                "limit": limit,
                "regex": regex
            })
        }
        "recent" => {
            let hours = match args.get("hours") {
                None => 24.0,
                Some(value) => value
                    .as_f64()
                    .filter(|hours| (0.0..=MAX_RECENT_HOURS as f64).contains(hours))
                    .ok_or_else(|| {
                        format!("recent: 'hours' must be a number in 0..={MAX_RECENT_HOURS}")
                    })?,
            };
            let kind = optional_string(args, "kind")?;
            let path = optional_string(args, "path")?;
            let limit = match args.get("limit") {
                None => 50,
                Some(value) => value
                    .as_u64()
                    .filter(|&n| n <= 1000)
                    .ok_or("recent: 'limit' must be an integer in 0..=1000")?,
            };
            // Include the first whole second inside a fractional window.
            let since = crate::index::now_unix().saturating_sub((hours * 3600.0) as i64);
            json!({"cmd": "recent", "since": since, "kind": kind, "query": path, "limit": limit})
        }
        "stats" => json!({"cmd": "stats"}),
        other => return Err(format!("unknown tool: {}", other)),
    };
    match client::request(socket, &req) {
        Ok(resp) => {
            if resp["ok"].as_bool() == Some(false) {
                let err = resp["error"].as_str().unwrap_or("daemon error").to_string();
                return Ok(json!({
                    "content": [{ "type": "text", "text": err }],
                    "isError": true
                }));
            }
            let text = match name {
                "search" => {
                    client::format_search_digest(&resp, args["query"].as_str().unwrap_or(""), 0)
                }
                "recent" => client::format_recent_digest(&resp, &req),
                _ => client::format_stats(&resp),
            };
            Ok(json!({
                "content": [{ "type": "text", "text": text }]
            }))
        }
        Err(e) => Ok(json!({
            "content": [{ "type": "text", "text": e }],
            "isError": true
        })),
    }
}

fn optional_string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        None => Ok(""),
        Some(value) => value
            .as_str()
            .ok_or_else(|| format!("recent: '{}' must be a string", key)),
    }
}
