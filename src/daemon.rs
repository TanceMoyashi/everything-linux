//! The resident daemon: holds the index in memory, serves searches over a
//! Unix domain socket, and keeps the index fresh with inotify.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::index::{now_unix, walk_root, Index};
use crate::protocol::{Request, ResultEntry, SearchResponse, StatsResponse};
use crate::query;
use crate::watcher::{Event, Watcher};

pub struct DaemonOpts {
    pub roots: Vec<String>,
    pub socket: PathBuf,
    pub snapshot: PathBuf,
    /// full re-walk interval in hours (0 = never)
    pub refresh_hours: u64,
}

pub struct Shared {
    pub index: RwLock<Index>,
    pub roots: Vec<String>,
    pub snapshot: PathBuf,
    pub started: Instant,
    pub events_applied: AtomicU64,
    pub watch_overflow: AtomicBool,
    pub refreshing: AtomicBool,
    pub watched_dirs: AtomicUsize,
}

pub fn run_daemon(opts: DaemonOpts) -> std::io::Result<()> {
    // Refuse to start a second daemon on the same socket.
    if UnixStream::connect(&opts.socket).is_ok() {
        eprintln!(
            "everything-linux: a daemon is already running on {}",
            opts.socket.display()
        );
        std::process::exit(2);
    }
    let _ = std::fs::remove_file(&opts.socket);
    if let Some(parent) = opts.socket.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Initial index: snapshot when it covers the same roots, else empty
    // (the watcher thread reconciles with a full walk right away).
    let mut initial = Index {
        entries: Vec::new(),
        roots: opts.roots.clone(),
        built_unix: 0,
    };
    if let Ok(snap) = Index::load(&opts.snapshot) {
        if snap.roots == opts.roots {
            initial = snap;
        }
    }

    let shared = Arc::new(Shared {
        index: RwLock::new(initial),
        roots: opts.roots.clone(),
        snapshot: opts.snapshot.clone(),
        started: Instant::now(),
        events_applied: AtomicU64::new(0),
        watch_overflow: AtomicBool::new(false),
        refreshing: AtomicBool::new(false),
        watched_dirs: AtomicUsize::new(0),
    });

    let listener = UnixListener::bind(&opts.socket)?;
    let _ = std::fs::set_permissions(&opts.socket, std::fs::Permissions::from_mode(0o600));
    eprintln!(
        "everything-linux daemon: roots={:?} socket={}",
        opts.roots,
        opts.socket.display()
    );

    let watcher_shared = Arc::clone(&shared);
    let refresh = Duration::from_secs(opts.refresh_hours.saturating_mul(3600));
    std::thread::spawn(move || watcher_loop(watcher_shared, refresh));

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let sh = Arc::clone(&shared);
                std::thread::spawn(move || handle_connection(s, sh));
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn handle_connection(stream: UnixStream, shared: Arc<Shared>) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut writer = stream;
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let resp = dispatch(line.trim(), &shared);
    let _ = writeln!(writer, "{}", resp);
}

fn dispatch(line: &str, shared: &Shared) -> String {
    let req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return serde_json::to_string(&SearchResponse::error(format!("bad request: {}", e)))
                .unwrap()
        }
    };
    match req.cmd.as_str() {
        "search" => {
            let t0 = Instant::now();
            let q = match query::parse(&req.query, req.regex, req.case_sensitive) {
                Ok(q) => q,
                Err(e) => return serde_json::to_string(&SearchResponse::error(e)).unwrap(),
            };
            let idx = shared.index.read().unwrap();
            let out = idx.search(&q, req.limit, req.offset);
            let resp = SearchResponse {
                ok: true,
                error: None,
                total: out.total,
                truncated: out.total > req.offset + out.results.len(),
                took_ms: t0.elapsed().as_secs_f64() * 1000.0,
                results: out
                    .results
                    .iter()
                    .map(|e| ResultEntry {
                        path: e.path.clone(),
                        size: e.size,
                        mtime: e.mtime,
                        is_dir: e.is_dir,
                    })
                    .collect(),
            };
            serde_json::to_string(&resp).unwrap()
        }
        "stats" | "doctor" => {
            let idx = shared.index.read().unwrap();
            let resp = StatsResponse {
                ok: true,
                version: env!("CARGO_PKG_VERSION").to_string(),
                entries: idx.entries.len(),
                dirs_watched: shared.watched_dirs.load(Ordering::Relaxed),
                roots: idx.roots.clone(),
                built_unix: idx.built_unix,
                events_applied: shared.events_applied.load(Ordering::Relaxed),
                watch_overflow: shared.watch_overflow.load(Ordering::Relaxed),
                refreshing: shared.refreshing.load(Ordering::Relaxed),
                uptime_secs: shared.started.elapsed().as_secs(),
            };
            serde_json::to_string(&resp).unwrap()
        }
        "ping" => "{\"ok\":true}".to_string(),
        other => {
            serde_json::to_string(&SearchResponse::error(format!("unknown cmd: {}", other)))
                .unwrap()
        }
    }
}

/// Full re-walk of all roots: rebuild entries, (re)register watches,
/// persist a snapshot. Runs inside the watcher thread.
fn reconcile(shared: &Shared, watcher: &mut Watcher) {
    shared.refreshing.store(true, Ordering::Relaxed);
    let mut all_entries = Vec::new();
    let mut all_dirs: Vec<PathBuf> = Vec::new();
    for r in &shared.roots {
        let (entries, dirs, _err) = walk_root(Path::new(r));
        all_entries.extend(entries);
        all_dirs.extend(dirs);
    }
    watcher.add_watches(&all_dirs);
    {
        let mut idx = shared.index.write().unwrap();
        idx.entries = all_entries;
        idx.sort_entries();
        idx.built_unix = now_unix();
    }
    shared
        .watched_dirs
        .store(watcher.watched_dirs(), Ordering::Relaxed);
    if let Ok(idx) = shared.index.read() {
        let _ = idx.save(&shared.snapshot);
    }
    shared.refreshing.store(false, Ordering::Relaxed);
}

fn apply_event(shared: &Shared, watcher: &mut Watcher, ev: &Event) -> bool {
    // Returns true when the index changed.
    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
        shared.watch_overflow.store(true, Ordering::Relaxed);
        return false;
    }
    let mut idx = shared.index.write().unwrap();
    if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 && ev.name.is_none() {
        idx.remove_path(&ev.dir);
        drop(idx);
        watcher.forget_below(&ev.dir);
        return true;
    }
    let path = match ev.path() {
        Some(p) => p,
        None => return false,
    };
    let p = Path::new(&path);
    if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
        if ev.is_dir {
            let dirs = idx.refresh_subtree(p);
            drop(idx);
            watcher.add_watches(&dirs);
        } else {
            idx.upsert_path(p);
        }
        return true;
    }
    if ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
        idx.remove_path(&path);
        let was_dir = ev.is_dir;
        drop(idx);
        if was_dir {
            watcher.forget_below(&path);
        }
        return true;
    }
    if ev.mask & (libc::IN_MODIFY | libc::IN_ATTRIB) != 0 {
        idx.upsert_path(p);
        return true;
    }
    false
}

fn watcher_loop(shared: Arc<Shared>, refresh_interval: Duration) {
    let mut watcher = match Watcher::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("everything-linux: inotify init failed: {}", e);
            return;
        }
    };
    reconcile(&shared, &mut watcher);
    let mut last_snapshot = Instant::now();
    let mut last_refresh = Instant::now();
    let mut dirty = false;
    loop {
        let events = watcher.poll_events(500);
        if !events.is_empty() {
            let overflow = events.iter().any(|e| e.mask & libc::IN_Q_OVERFLOW != 0);
            for ev in &events {
                if apply_event(&shared, &mut watcher, ev) {
                    dirty = true;
                    shared.events_applied.fetch_add(1, Ordering::Relaxed);
                }
            }
            shared
                .watched_dirs
                .store(watcher.watched_dirs(), Ordering::Relaxed);
            if overflow {
                reconcile(&shared, &mut watcher);
                shared.watch_overflow.store(false, Ordering::Relaxed);
                dirty = false;
                last_snapshot = Instant::now();
                last_refresh = Instant::now();
            }
        }
        if dirty && last_snapshot.elapsed() > Duration::from_secs(30) {
            if let Ok(idx) = shared.index.read() {
                let _ = idx.save(&shared.snapshot);
            }
            dirty = false;
            last_snapshot = Instant::now();
        }
        if refresh_interval > Duration::ZERO && last_refresh.elapsed() >= refresh_interval {
            reconcile(&shared, &mut watcher);
            last_refresh = Instant::now();
            last_snapshot = Instant::now();
            dirty = false;
        }
    }
}
