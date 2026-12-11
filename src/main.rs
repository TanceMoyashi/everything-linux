//! tutto — instant filename search for Linux CLI and AI
//! agents. An original implementation inspired by Everything
//! (voidtools): a resident daemon keeps a filename index fresh with
//! inotify; a thin CLI and an MCP (stdio) front-end query it over a
//! Unix domain socket.

mod client;
mod daemon;
mod index;
mod journal;
mod mcp;
mod paths;
mod protocol;
mod query;
mod util;
mod watcher;

use std::path::PathBuf;
use std::process::exit;

fn main() {
    // args_os + lossy conversion: valid non-UTF-8 paths must not
    // panic the CLI before it can even parse the subcommand. (Index
    // paths are stored as lossy UTF-8 strings throughout; see README.)
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let code = real_main(&args);
    exit(code);
}

fn usage() {
    eprintln!(
        "tutto {}\n\n\
USAGE:\n\
  tutto daemon [--root PATH]... [--socket PATH] [--refresh-hours N] [--journal-max-entries N] [--journal-max-days N]\n\
  tutto search [--limit N] [--offset N] [--regex] [--case-sensitive] [--json] [--socket PATH] <query...>\n\
  tutto recent [--since DUR|UNIX] [--kind KIND] [--path SUBSTR] [--limit N] [--offset N] [--json] [--socket PATH]\n\
  tutto stats [--socket PATH]\n\
  tutto doctor [--socket PATH]\n\
  tutto mcp\n\n\
The daemon must be running for search/recent/stats/mcp to work.",
        env!("CARGO_PKG_VERSION")
    );
}

fn real_main(args: &[String]) -> i32 {
    if args.is_empty() {
        usage();
        return 2;
    }
    match args[0].as_str() {
        "daemon" => cmd_daemon(&args[1..]),
        "search" => cmd_search(&args[1..]),
        "recent" => cmd_recent(&args[1..]),
        "stats" => cmd_stats(&args[1..], false),
        "doctor" => cmd_stats(&args[1..], true),
        "mcp" => mcp::run_mcp(),
        "--version" | "-V" => {
            println!("tutto {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "--help" | "-h" | "help" => {
            usage();
            0
        }
        other => {
            eprintln!("unknown subcommand: {}", other);
            usage();
            2
        }
    }
}

/// Extract `--socket PATH` (shared by client subcommands).
fn take_socket(args: &[String]) -> (PathBuf, Vec<String>) {
    let mut socket = paths::default_socket();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--socket" && i + 1 < args.len() {
            socket = PathBuf::from(&args[i + 1]);
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    (socket, rest)
}

fn cmd_daemon(args: &[String]) -> i32 {
    let mut roots: Vec<String> = Vec::new();
    let mut socket = paths::default_socket();
    let mut refresh_hours: u64 = 24;
    let mut journal_max_entries = journal::DEFAULT_MAX_ENTRIES;
    let mut journal_max_days = journal::DEFAULT_MAX_DAYS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" if i + 1 < args.len() => {
                roots.push(args[i + 1].clone());
                i += 2;
            }
            "--socket" if i + 1 < args.len() => {
                socket = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--refresh-hours" if i + 1 < args.len() => {
                refresh_hours = args[i + 1].parse().unwrap_or(24);
                i += 2;
            }
            "--journal-max-entries" if i + 1 < args.len() => {
                match args[i + 1].parse() {
                    Ok(n) if n >= 1 => journal_max_entries = n,
                    _ => {
                        eprintln!("daemon: --journal-max-entries requires a positive integer");
                        return 2;
                    }
                }
                i += 2;
            }
            "--journal-max-days" if i + 1 < args.len() => {
                match args[i + 1].parse() {
                    Ok(n) if n >= 1 => journal_max_days = n,
                    _ => {
                        eprintln!("daemon: --journal-max-days requires a positive integer");
                        return 2;
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("daemon: unknown or incomplete option: {}", other);
                return 2;
            }
        }
    }
    if roots.is_empty() {
        roots.push(paths::default_root());
    }
    // Canonicalize roots so index paths and inotify paths agree.
    let mut roots: Vec<String> = roots
        .iter()
        .map(|r| {
            std::fs::canonicalize(r)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| r.clone())
        })
        .collect();
    roots.sort();
    roots.dedup();
    // Drop roots contained in another root: their entries would be
    // indexed twice.
    let all = roots.clone();
    roots.retain(|r| {
        let covered = all.iter().any(|other| {
            if other == r {
                return false;
            }
            if other == "/" {
                return r.starts_with('/');
            }
            r.starts_with(&format!("{}/", other))
        });
        if covered {
            eprintln!("daemon: root {} is inside another root; skipping", r);
        }
        !covered
    });
    match daemon::run_daemon(daemon::DaemonOpts {
        roots,
        socket,
        snapshot: paths::default_snapshot(),
        journal: paths::default_journal(),
        journal_max_entries,
        journal_max_days,
        refresh_hours,
    }) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("daemon failed: {}", e);
            1
        }
    }
}

fn cmd_search(args: &[String]) -> i32 {
    let (socket, args) = take_socket(args);
    let mut limit = 50usize;
    let mut offset = 0usize;
    let mut regex = false;
    let mut case_sensitive = false;
    let mut json_out = false;
    let mut terms: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" | "-n" if i + 1 < args.len() => {
                limit = args[i + 1].parse().unwrap_or(50);
                i += 2;
            }
            "--offset" if i + 1 < args.len() => {
                offset = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--regex" | "-r" => {
                regex = true;
                i += 1;
            }
            "--case-sensitive" | "-c" => {
                case_sensitive = true;
                i += 1;
            }
            "--json" | "-j" => {
                json_out = true;
                i += 1;
            }
            s => {
                terms.push(s.to_string());
                i += 1;
            }
        }
    }
    if terms.is_empty() {
        eprintln!("search: a query is required");
        return 2;
    }
    let q = terms.join(" ");
    let req = serde_json::json!({
        "cmd": "search",
        "query": q,
        "limit": limit,
        "offset": offset,
        "regex": regex,
        "case_sensitive": case_sensitive
    });
    match client::request(&socket, &req) {
        Ok(resp) => {
            if resp["ok"].as_bool() == Some(false) {
                eprintln!(
                    "search failed: {}",
                    resp["error"].as_str().unwrap_or("unknown error")
                );
                return 1;
            }
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print!("{}", client::format_search_digest(&resp, &q, offset as u64));
            }
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn parse_since(value: &str, now: i64) -> Option<i64> {
    let unit = match value.as_bytes().last() {
        Some(b'm') => 60,
        Some(b'h') => 3_600,
        Some(b'd') => 86_400,
        _ => return value.parse().ok(),
    };
    let count: i64 = value[..value.len() - 1].parse().ok()?;
    if count < 0 {
        return None;
    }
    now.checked_sub(count.checked_mul(unit)?)
}

fn cmd_recent(args: &[String]) -> i32 {
    let mut socket = paths::default_socket();
    let now = index::now_unix();
    let mut since = now - 86_400;
    let mut kind = "";
    let mut query = "";
    let mut limit = 50usize;
    let mut offset = 0usize;
    let mut json_out = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--json" {
            json_out = true;
            continue;
        }
        let valid = match arg.as_str() {
            "--since" => args
                .next()
                .and_then(|value| parse_since(value, now))
                .map(|value| since = value),
            "--kind" => args.next().map(|value| kind = value),
            "--path" => args.next().map(|value| query = value),
            "--socket" => args.next().map(|value| socket = PathBuf::from(value)),
            "--limit" => args
                .next()
                .and_then(|value| value.parse().ok())
                .map(|value| limit = value),
            "--offset" => args
                .next()
                .and_then(|value| value.parse().ok())
                .map(|value| offset = value),
            _ => None,
        };
        if valid.is_none() {
            eprintln!(
                "recent: unknown option or missing or invalid value: {}",
                arg
            );
            return 2;
        }
    }

    let req = serde_json::json!({
        "cmd": "recent",
        "since": since,
        "kind": kind,
        "query": query,
        "limit": limit,
        "offset": offset
    });
    match client::request(&socket, &req) {
        Ok(resp) if resp["ok"].as_bool() == Some(true) => {
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print!("{}", client::format_recent_digest(&resp, &req));
            }
            0
        }
        Ok(resp) => {
            eprintln!(
                "recent failed: {}",
                resp["error"].as_str().unwrap_or("unknown error")
            );
            1
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn cmd_stats(args: &[String], doctor: bool) -> i32 {
    let (socket, _rest) = take_socket(args);
    let req = serde_json::json!({"cmd": "stats"});
    match client::request(&socket, &req) {
        Ok(resp) => {
            print!("{}", client::format_stats(&resp));
            if doctor && resp["watcher_alive"].as_bool() != Some(true) {
                eprintln!("doctor: WARNING — the inotify watcher is not running; results may be stale");
                return 1;
            }
            if doctor && resp["watch_overflow"].as_bool() == Some(true) {
                eprintln!("doctor: WARNING — inotify queue overflowed; a re-walk is pending");
                return 1;
            }
            if doctor && resp["watch_failures"].as_u64().unwrap_or(0) > 0 {
                eprintln!(
                    "doctor: WARNING — {} directories could not be watched; changes there are not tracked",
                    resp["watch_failures"].as_u64().unwrap_or(0)
                );
                return 1;
            }
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}
