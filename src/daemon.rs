//! The resident daemon: holds the index in memory, serves searches over a
//! Unix domain socket, and keeps the index fresh with inotify.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::index::{now_unix, Entry, Index};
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
    pub snapshot_str: String,
    pub started: Instant,
    pub events_applied: AtomicU64,
    pub watch_overflow: AtomicBool,
    pub refreshing: AtomicBool,
    pub watcher_alive: AtomicBool,
    pub watched_dirs: AtomicUsize,
}

pub fn run_daemon(opts: DaemonOpts) -> std::io::Result<()> {
    if let Some(parent) = opts.socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Single-instance lock, held for the daemon's whole lifetime. This
    // (not a connect probe) is what makes stale-socket cleanup safe:
    // while we hold the lock, no other daemon can be bound to the path.
    let lock_path = opts.socket.with_extension("lock");
    let lock_file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .open(&lock_path)?;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        eprintln!(
            "everything-linux: another daemon is already running (lock {})",
            lock_path.display()
        );
        std::process::exit(2);
    }
    // Clean up a stale socket file — but only if it really is a socket.
    match fs::symlink_metadata(&opts.socket) {
        Ok(md) => {
            use std::os::unix::fs::FileTypeExt;
            if md.file_type().is_socket() {
                let _ = std::fs::remove_file(&opts.socket);
            } else {
                eprintln!(
                    "everything-linux: {} exists and is not a socket; refusing to remove it",
                    opts.socket.display()
                );
                std::process::exit(2);
            }
        }
        Err(_) => {}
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
        snapshot_str: opts.snapshot.to_string_lossy().into_owned(),
        snapshot: opts.snapshot.clone(),
        started: Instant::now(),
        events_applied: AtomicU64::new(0),
        watch_overflow: AtomicBool::new(false),
        refreshing: AtomicBool::new(false),
        watcher_alive: AtomicBool::new(false),
        watched_dirs: AtomicUsize::new(0),
    });

    // Bind under a restrictive umask so the socket is owner-only from
    // the moment it exists, then verify the mode explicitly.
    let listener = unsafe {
        let old = libc::umask(0o077);
        let bound = UnixListener::bind(&opts.socket);
        libc::umask(old);
        bound?
    };
    std::fs::set_permissions(&opts.socket, std::fs::Permissions::from_mode(0o600))?;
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
                // Ignore spawn failure (resource exhaustion): one
                // failed connection must not take the daemon down.
                let _ = std::thread::Builder::new().spawn(move || handle_connection(s, sh));
            }
            Err(_) => continue,
        }
    }
    drop(lock_file);
    Ok(())
}

const MAX_REQUEST_LINE: u64 = 64 * 1024;
const MAX_RESULTS: usize = 1000;

fn handle_connection(stream: UnixStream, shared: Arc<Shared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    })
    .take(MAX_REQUEST_LINE);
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
            let limit = req.limit.min(MAX_RESULTS);
            let resp = {
                let idx = shared.index.read().unwrap();
                let out = idx.search(&q, limit, req.offset);
                SearchResponse {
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
                }
            };
            serde_json::to_string(&resp).unwrap()
        }
        "stats" | "doctor" => {
            let resp = {
                let idx = shared.index.read().unwrap();
                StatsResponse {
                    ok: true,
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    entries: idx.entries.len(),
                    dirs_watched: shared.watched_dirs.load(Ordering::Relaxed),
                    roots: idx.roots.clone(),
                    built_unix: idx.built_unix,
                    events_applied: shared.events_applied.load(Ordering::Relaxed),
                    watch_overflow: shared.watch_overflow.load(Ordering::Relaxed),
                    refreshing: shared.refreshing.load(Ordering::Relaxed),
                    watcher_alive: shared.watcher_alive.load(Ordering::Relaxed),
                    uptime_secs: shared.started.elapsed().as_secs(),
                }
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

/// Walk a tree while registering inotify watches **before** reading
/// each directory, so a change can never fall between enumeration and
/// watch registration: anything after registration arrives as an
/// event, anything before is in the enumeration. Symlinks are not
/// followed (a queued directory is re-checked with symlink_metadata
/// before descending, in case it was swapped for a link). The start
/// directory itself is not included in the returned entries. The
/// daemon's own snapshot files are never indexed.
fn watched_walk(watcher: &mut Watcher, root: &Path, snapshot_str: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(root.to_path_buf());
    while let Some(d) = queue.pop_front() {
        match fs::symlink_metadata(&d) {
            Ok(md) => {
                if !md.file_type().is_dir() {
                    continue;
                }
            }
            Err(_) => continue,
        }
        watcher.add_watch(&d);
        let rd = match fs::read_dir(&d) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let ps = p.to_string_lossy().into_owned();
            if ps == snapshot_str || ps.starts_with(&format!("{}.tmp", snapshot_str)) {
                continue;
            }
            let is_dir = ent.file_type().map(|f| f.is_dir()).unwrap_or(false);
            if let Some(e) = Entry::from_fs(&p) {
                entries.push(e);
            }
            if is_dir {
                queue.push_back(p);
            }
        }
    }
    entries
}

/// Full re-walk of all roots: rebuild entries and watches, persist a
/// snapshot. Runs inside the watcher thread; disk I/O happens outside
/// the index lock.
fn reconcile(shared: &Shared, watcher: &mut Watcher) {
    shared.refreshing.store(true, Ordering::Relaxed);
    // Bookkeeping may be stale (e.g. IN_IGNORED lost in an overflow):
    // rebuild it from scratch. Re-adding a watch on an inode the
    // kernel already watches returns its existing wd, so this is safe.
    watcher.clear_maps();
    let mut all_entries = Vec::new();
    for r in &shared.roots {
        all_entries.extend(watched_walk(watcher, Path::new(r), &shared.snapshot_str));
    }
    {
        let mut idx = shared.index.write().unwrap();
        idx.entries = all_entries;
        idx.dedup_entries();
        idx.built_unix = now_unix();
    }
    shared
        .watched_dirs
        .store(watcher.watched_dirs(), Ordering::Relaxed);
    save_snapshot(shared);
    shared.refreshing.store(false, Ordering::Relaxed);
}

fn save_snapshot(shared: &Shared) {
    // Clone under the lock, write without it: a slow disk must not
    // stall searches.
    let copy = {
        let idx = shared.index.read().unwrap();
        Index {
            entries: idx.entries.clone(),
            roots: idx.roots.clone(),
            built_unix: idx.built_unix,
        }
    };
    let _ = copy.save(&shared.snapshot);
}

fn is_snapshot_path(shared: &Shared, path: &str) -> bool {
    path == shared.snapshot_str || path.starts_with(&format!("{}.tmp", shared.snapshot_str))
}

/// True when `path` is a proper descendant of one of the roots.
fn under_roots(shared: &Shared, path: &str) -> bool {
    shared.roots.iter().any(|r| {
        path.len() > r.len()
            && path.starts_with(r.as_str())
            && path.as_bytes()[r.len()] == b'/'
    })
}

fn touch_parent(shared: &Shared, idx: &mut Index, path: &str) {
    // A child's create/delete/rename also changes the parent
    // directory's mtime. The parent of a top-level entry is the root
    // itself, which is not an index entry — under_roots excludes it.
    if let Some(pos) = path.rfind('/') {
        let parent = if pos == 0 { "/".to_string() } else { path[..pos].to_string() };
        if under_roots(shared, &parent) {
            idx.upsert_path(Path::new(&parent));
        }
    }
}

fn apply_event(shared: &Shared, watcher: &mut Watcher, ev: &Event) -> bool {
    // Returns true when the index changed.
    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
        shared.watch_overflow.store(true, Ordering::Relaxed);
        return false;
    }
    if ev.name.is_none() && ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
        // Resolve the directory through the watch map *now*: the path
        // recorded at decode time can be stale (rename forth and back
        // inside one read batch).
        let dir = watcher
            .dir_for_wd(ev.wd)
            .unwrap_or_else(|| ev.dir.clone());
        if ev.mask & libc::IN_MOVE_SELF != 0 && Path::new(&dir).is_dir() {
            // The directory still lives at its recorded path (it was
            // renamed back, or the parent events already fixed the
            // bookkeeping). The watch follows the inode; keep it.
            return false;
        }
        {
            let mut idx = shared.index.write().unwrap();
            idx.remove_path(&dir);
        }
        watcher.forget_below(&dir);
        return true;
    }
    let path = match ev.path() {
        Some(p) => p,
        None => return false,
    };
    if is_snapshot_path(shared, &path) {
        return false;
    }
    if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
        if ev.is_dir {
            // Walk first (registers watches, reads the current state),
            // then merge under the lock.
            let mut entries = watched_walk(watcher, Path::new(&path), &shared.snapshot_str);
            if let Some(e) = Entry::from_fs(Path::new(&path)) {
                entries.insert(0, e);
            }
            let mut idx = shared.index.write().unwrap();
            idx.replace_subtree(&path, entries);
            touch_parent(shared, &mut idx, &path);
            return true;
        }
        let mut idx = shared.index.write().unwrap();
        idx.upsert_path(Path::new(&path));
        touch_parent(shared, &mut idx, &path);
        return true;
    }
    if ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
        {
            let mut idx = shared.index.write().unwrap();
            idx.remove_path(&path);
            touch_parent(shared, &mut idx, &path);
        }
        if ev.is_dir {
            watcher.forget_below(&path);
        }
        return true;
    }
    if ev.mask & (libc::IN_MODIFY | libc::IN_ATTRIB) != 0 {
        let mut idx = shared.index.write().unwrap();
        idx.upsert_path(Path::new(&path));
        return true;
    }
    false
}

fn watcher_loop(shared: Arc<Shared>, refresh_interval: Duration) {
    let mut watcher = match Watcher::new() {
        Ok(w) => w,
        Err(e) => {
            // watcher_alive stays false, which stats/doctor surface.
            eprintln!("everything-linux: inotify init failed: {}", e);
            return;
        }
    };
    reconcile(&shared, &mut watcher);
    shared.watcher_alive.store(true, Ordering::Relaxed);
    let mut last_snapshot = Instant::now();
    let mut last_refresh = Instant::now();
    let mut dirty = false;
    loop {
        let events = watcher.poll_events(500);
        shared
            .watched_dirs
            .store(watcher.watched_dirs(), Ordering::Relaxed);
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
            save_snapshot(&shared);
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
