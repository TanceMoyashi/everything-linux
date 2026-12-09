//! MCP server over stdio (JSON-RPC), exposing the daemon's search as
//! tools for AI agents. Hand-rolled like fastsh-linux: the protocol
//! surface we need is tiny.

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::client;
use crate::paths;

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
            Err(_) => continue,
        };
        if let Some(resp) = handle(&msg, &socket) {
            let _ = writeln!(output, "{}", serde_json::to_string(&resp).unwrap());
            let _ = output.flush();
        }
    }
}

fn handle(msg: &Value, socket: &PathBuf) -> Option<Value> {
    let method = msg["method"].as_str().unwrap_or("");
    let id = msg.get("id").cloned();
    match method {
        "initialize" => id.map(|id| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "everything-linux",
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
            let args = msg["params"]["arguments"].clone();
            let result = call_tool(name, &args, socket);
            Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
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
            "name": "stats",
            "description": "Index statistics: entry count, watched directories, roots, freshness state.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn call_tool(name: &str, args: &Value, socket: &PathBuf) -> Value {
    let req = match name {
        "search" => {
            let q = args["query"].as_str().unwrap_or("");
            json!({
                "cmd": "search",
                "query": q,
                "limit": args["limit"].as_u64().unwrap_or(50),
                "regex": args["regex"].as_bool().unwrap_or(false)
            })
        }
        "stats" => json!({"cmd": "stats"}),
        other => {
            return json!({
                "content": [{ "type": "text", "text": format!("unknown tool: {}", other) }],
                "isError": true
            })
        }
    };
    match client::request(socket, &req) {
        Ok(resp) => {
            if resp["ok"].as_bool() == Some(false) {
                let err = resp["error"].as_str().unwrap_or("daemon error").to_string();
                return json!({
                    "content": [{ "type": "text", "text": err }],
                    "isError": true
                });
            }
            let text = if name == "search" {
                client::format_search_digest(&resp, args["query"].as_str().unwrap_or(""))
            } else {
                client::format_stats(&resp)
            };
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": resp
            })
        }
        Err(e) => json!({
            "content": [{ "type": "text", "text": e }],
            "isError": true
        }),
    }
}
