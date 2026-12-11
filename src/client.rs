//! Client side of the socket protocol, plus the human-readable
//! digest formatting used by the CLI.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::util::{fmt_local_time, fmt_size, fmt_time};

pub fn request(socket: &Path, req: &serde_json::Value) -> Result<serde_json::Value, String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| {
        format!(
            "cannot connect to daemon at {} ({}) — start it with: tutto daemon",
            socket.display(),
            e
        )
    })?;
    let line = serde_json::to_string(req).unwrap();
    writeln!(stream, "{}", line).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).map_err(|e| e.to_string())?;
    if resp.trim().is_empty() {
        return Err("empty response from daemon".to_string());
    }
    serde_json::from_str(resp.trim()).map_err(|e| format!("bad response: {}", e))
}

/// Render a search response as a compact digest: totals first, then one
/// line per result, then a truncation note when results were cut.
/// `offset` is how many hits were skipped before this page.
pub fn format_search_digest(resp: &serde_json::Value, query: &str, offset: u64) -> String {
    let total = resp["total"].as_u64().unwrap_or(0);
    let took = resp["took_ms"].as_f64().unwrap_or(0.0);
    let results = resp["results"].as_array().cloned().unwrap_or_default();
    let truncated = resp["truncated"].as_bool().unwrap_or(false);
    let mut out = String::new();
    out.push_str(&format!(
        "{} hits for \"{}\" (showing {}, {:.1} ms)\n",
        total,
        query,
        results.len(),
        took
    ));
    for r in &results {
        let path = r["path"].as_str().unwrap_or("");
        let is_dir = r["is_dir"].as_bool().unwrap_or(false);
        if is_dir {
            out.push_str(&format!("{}/\n", path));
        } else {
            out.push_str(&format!(
                "{}  |  {}  |  {}\n",
                path,
                fmt_size(r["size"].as_u64().unwrap_or(0)),
                fmt_time(r["mtime"].as_i64().unwrap_or(0))
            ));
        }
    }
    if truncated {
        let shown_end = offset + results.len() as u64;
        out.push_str(&format!(
            "… {} more — narrow the query or raise --limit\n",
            total.saturating_sub(shown_end)
        ));
    }
    out
}

pub fn format_recent_digest(resp: &serde_json::Value, req: &serde_json::Value) -> String {
    let total = resp["total"].as_u64().unwrap_or(0);
    let took = resp["took_ms"].as_f64().unwrap_or(0.0);
    let offset = req["offset"].as_u64().unwrap_or(0);
    let since = fmt_local_time(req["since"].as_i64().unwrap_or(0));
    let kind = req["kind"].as_str().unwrap_or("");
    let query = req["query"].as_str().unwrap_or("");
    let results = resp["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut summary = format!("since {}", since);
    if !kind.is_empty() {
        summary.push_str(&format!(", kind {}", kind));
    }
    if !query.is_empty() {
        summary.push_str(&format!(", path contains {:?}", query));
    }
    let mut out = format!(
        "{} changes {} (showing {}, {:.1} ms)\n",
        total,
        summary,
        results.len(),
        took
    );
    for record in results {
        let time = fmt_local_time(record["time"].as_i64().unwrap_or(0));
        let kind = record["kind"].as_str().unwrap_or("");
        let path = record["path"].as_str().unwrap_or("");
        out.push_str(&format!("{}  |  {}  |  {}", time, kind, path));
        if let Some(new_path) = record["new_path"].as_str() {
            out.push_str(&format!(" -> {}", new_path));
        }
        out.push('\n');
    }
    if resp["truncated"].as_bool() == Some(true) {
        let remaining = total
            .saturating_sub(offset)
            .saturating_sub(results.len() as u64);
        out.push_str(&format!(
            "… {} more — narrow the query or raise the limit\n",
            remaining
        ));
    }
    out
}

pub fn format_stats(resp: &serde_json::Value) -> String {
    format!(
        "tutto {}\nentries: {}\njournal entries: {}\ndirs watched: {}\nroots: {}\nindex built: {}\nevents applied: {}\nwatch overflow: {}\nrefreshing: {}\nwatcher alive: {}\nwatch failures: {}\nuptime: {}s\n",
        resp["version"].as_str().unwrap_or("?"),
        resp["entries"].as_u64().unwrap_or(0),
        resp["journal_entries"].as_u64().unwrap_or(0),
        resp["dirs_watched"].as_u64().unwrap_or(0),
        resp["roots"]
            .as_array()
            .map(|a| a
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_default(),
        fmt_time(resp["built_unix"].as_i64().unwrap_or(0)),
        resp["events_applied"].as_u64().unwrap_or(0),
        resp["watch_overflow"].as_bool().unwrap_or(false),
        resp["refreshing"].as_bool().unwrap_or(false),
        resp["watcher_alive"].as_bool().unwrap_or(false),
        resp["watch_failures"].as_u64().unwrap_or(0),
        resp["uptime_secs"].as_u64().unwrap_or(0),
    )
}
