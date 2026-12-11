//! The resident daemon: holds the index in memory, serves searches over a
//! Unix domain socket, and keeps the index fresh with inotify.

use std::collections::{HashSet, VecDeque};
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
use crate::journal::{self, Journal, Kind, Record};
use crate::protocol::{Request, ResultEntry, SearchResponse, StatsResponse};
use crate::query;
use crate::watcher::{Event, Watcher};

pub struct DaemonOpts {
    pub roots: Vec<String>,
    pub socket: PathBuf,
    pub snapshot: PathBuf,
    pub journal: PathBuf,
    pub journal_max_entries: usize,
    pub journal_max_days: u64,
    /// full re-walk interval in hours (0 = never)
    pub refresh_hours: u64,
}

pub struct Shared {
    pub index: RwLock<Index>,
    pub roots: Vec<String>,
    pub snapshot: PathBuf,
    own_paths: [String; 2],
    journal: RwLock<Journal>,
    pub started: Instant,
    pub events_applied: AtomicU64,
    pub watch_overflow: AtomicBool,
    pub refreshing: AtomicBool,
    pub watcher_alive: AtomicBool,
    pub watched_dirs: AtomicUsize,
    /// directories whose inotify watch registration failed during the
    /// last reconcile (plus any since): their changes are not seen.
    pub watch_failures: AtomicUsize,
    /// set when a root itself was replaced/moved: only a reconcile
    /// can heal that (a root has no watched parent to report it).
    pub needs_reconcile: AtomicBool,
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
            "tutto: another daemon is already running (lock {})",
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
                    "tutto: {} exists and is not a socket; refusing to remove it",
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

    let own_paths = [&opts.snapshot, &opts.journal].map(|file| {
        // The watched roots are canonical. Resolve the data directory
        // too, so a symlink to it does not bypass the exclusion.
        let path = file
            .parent()
            .and_then(|parent| {
                let _ = fs::create_dir_all(parent);
                Some(fs::canonicalize(parent).ok()?.join(file.file_name()?))
            })
            .unwrap_or_else(|| file.clone());
        path.to_string_lossy().into_owned()
    });
    initial
        .entries
        .retain(|entry| !is_own_path(&own_paths, &entry.path));
    let journal = Journal::load(
        opts.journal,
        opts.journal_max_entries,
        opts.journal_max_days,
        now_unix(),
    );

    let shared = Arc::new(Shared {
        index: RwLock::new(initial),
        roots: opts.roots.clone(),
        own_paths,
        journal: RwLock::new(journal),
        snapshot: opts.snapshot.clone(),
        started: Instant::now(),
        events_applied: AtomicU64::new(0),
        watch_overflow: AtomicBool::new(false),
        refreshing: AtomicBool::new(false),
        watcher_alive: AtomicBool::new(false),
        watched_dirs: AtomicUsize::new(0),
        watch_failures: AtomicUsize::new(0),
        needs_reconcile: AtomicBool::new(false),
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
        "tutto daemon: roots={:?} socket={}",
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
    // Read raw bytes, not a String: read_line would fail outright
    // when the cap cuts a multi-byte UTF-8 character in half, and we
    // want to answer "too long" cleanly in that case too.
    let mut raw: Vec<u8> = Vec::new();
    if reader.read_until(b'\n', &mut raw).is_err() {
        return;
    }
    if raw.len() as u64 >= MAX_REQUEST_LINE && !raw.ends_with(b"\n") {
        let resp = serde_json::to_string(&SearchResponse::error("request line too long")).unwrap();
        let _ = writeln!(writer, "{}", resp);
        return;
    }
    let line = String::from_utf8_lossy(&raw);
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
        "recent" => {
            let started = Instant::now();
            let response =
                shared
                    .journal
                    .read()
                    .unwrap()
                    .recent(&req, req.limit.min(MAX_RESULTS), started);
            serde_json::to_string(&response).unwrap()
        }
        "stats" | "doctor" => {
            let resp = {
                let idx = shared.index.read().unwrap();
                StatsResponse {
                    ok: true,
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    entries: idx.entries.len(),
                    journal_entries: shared.journal.read().unwrap().len(),
                    dirs_watched: shared.watched_dirs.load(Ordering::Relaxed),
                    roots: idx.roots.clone(),
                    built_unix: idx.built_unix,
                    events_applied: shared.events_applied.load(Ordering::Relaxed),
                    watch_overflow: shared.watch_overflow.load(Ordering::Relaxed),
                    refreshing: shared.refreshing.load(Ordering::Relaxed),
                    watcher_alive: shared.watcher_alive.load(Ordering::Relaxed),
                    watch_failures: shared.watch_failures.load(Ordering::Relaxed),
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
/// daemon's own data files are never indexed.
/// Returns (entries, watch_failures). A directory whose watch
/// registration fails is still enumerated (best effort), but the
/// failure is counted and surfaced via stats/doctor: its later
/// changes will not be seen until the next reconcile.
fn watched_walk(watcher: &mut Watcher, root: &Path, own_paths: &[String]) -> (Vec<Entry>, usize) {
    use std::os::unix::fs::MetadataExt;
    let mut entries = Vec::new();
    let mut failures = 0usize;
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(root.to_path_buf());
    while let Some(d) = queue.pop_front() {
        let key_before = match fs::symlink_metadata(&d) {
            Ok(md) => {
                if !md.file_type().is_dir() {
                    continue;
                }
                (md.dev(), md.ino())
            }
            Err(_) => continue,
        };
        if !watcher.add_watch(&d) {
            failures += 1;
        }
        // Re-check identity after registration: if the path was
        // swapped (e.g. for a symlink or another directory) between
        // the check, the watch registration, and now, the watch and
        // the enumeration could refer to different inodes. Drop the
        // watch and skip descending in that case.
        match fs::symlink_metadata(&d) {
            Ok(md) => {
                if !md.file_type().is_dir() || (md.dev(), md.ino()) != key_before {
                    watcher.forget_below(&d.to_string_lossy());
                    continue;
                }
            }
            Err(_) => {
                watcher.forget_below(&d.to_string_lossy());
                continue;
            }
        }
        let rd = match fs::read_dir(&d) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let ps = p.to_string_lossy().into_owned();
            if is_own_path(own_paths, &ps) {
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
    (entries, failures)
}

/// Full re-walk of all roots: rebuild entries and watches, persist a
/// snapshot. Runs inside the watcher thread; disk I/O happens outside
/// the index lock.
fn reconcile(shared: &Shared, watcher: &mut Watcher) {
    shared.refreshing.store(true, Ordering::Relaxed);
    // Start from a fresh inotify instance: closing the old fd drops
    // every kernel watch — including watches on subtrees that moved
    // out of the roots without our maps ever learning about it — and
    // discards the stale event queue. The walk below re-registers
    // everything it enumerates, so coverage is rebuilt exactly from
    // the current state of the tree.
    if let Err(e) = watcher.recreate() {
        eprintln!("tutto: inotify recreate failed: {}", e);
    }
    let mut all_entries = Vec::new();
    let mut failures = 0usize;
    for r in &shared.roots {
        let (entries, f) = watched_walk(watcher, Path::new(r), &shared.own_paths);
        all_entries.extend(entries);
        failures += f;
    }
    shared.watch_failures.store(failures, Ordering::Relaxed);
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
    if let Err(e) = Journal::compact(&shared.journal) {
        eprintln!("tutto: journal compaction failed: {}", e);
    }
}

fn is_own_path(own_paths: &[String], path: &str) -> bool {
    own_paths.iter().any(|own| {
        path == own
            || path
                .strip_prefix(own)
                .is_some_and(|suffix| suffix.starts_with(".tmp"))
    })
}

/// True when `path` is a proper descendant of one of the roots.
fn under_roots(shared: &Shared, path: &str) -> bool {
    shared.roots.iter().any(|r| {
        if r == "/" {
            path.len() > 1 && path.starts_with('/')
        } else {
            path.len() > r.len()
                && path.starts_with(r.as_str())
                && path.as_bytes()[r.len()] == b'/'
        }
    })
}

fn touch_parent(shared: &Shared, idx: &mut Index, path: &str) {
    // A child's create/delete/rename also changes the parent
    // directory's mtime. The parent of a top-level entry is the root
    // itself, which is not an index entry — under_roots excludes it.
    if let Some(pos) = path.rfind('/') {
        let parent = if pos == 0 {
            "/".to_string()
        } else {
            path[..pos].to_string()
        };
        if under_roots(shared, &parent) && !is_own_path(&shared.own_paths, &parent) {
            idx.upsert_path(Path::new(&parent));
        }
    }
}

fn apply_event(
    shared: &Shared,
    watcher: &mut Watcher,
    ev: &Event,
    removed_by_self: &mut Option<String>,
) -> bool {
    // Returns true when the index changed.
    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
        shared.watch_overflow.store(true, Ordering::Relaxed);
        return false;
    }
    if ev.name.is_none() && ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
        use std::os::unix::fs::MetadataExt;
        // Resolve the directory through the watch map *now*: the path
        // recorded at decode time can be stale (rename forth and back
        // inside one read batch). Compare inodes, not just existence:
        // the recorded path may have been reused by a *different*
        // directory after ours moved away.
        let (dir, key) = match watcher.entry_for_wd(ev.wd) {
            Some((d, k)) => (d, Some(k)),
            None => (ev.dir.clone(), None),
        };
        let current = fs::symlink_metadata(&dir)
            .ok()
            .filter(|m| m.file_type().is_dir())
            .map(|m| (m.dev(), m.ino()));
        match (key, current) {
            (Some(k), Some(c)) if k == c => {
                // Our directory still lives at its recorded path
                // (renamed back, or parent events already fixed the
                // bookkeeping). The watch follows the inode; keep it.
                return false;
            }
            (Some(_), Some(_)) => {
                // The path now hosts a different directory. Entries
                // at this path belong to the replacement and are
                // handled by the parent watch's events; only drop
                // our (dead) watch bookkeeping. Exception: when the
                // replaced directory is a root, there is no watched
                // parent — ask the watcher loop for a reconcile.
                watcher.forget_below(&dir);
                if shared.roots.iter().any(|r| *r == dir) {
                    shared.needs_reconcile.store(true, Ordering::Relaxed);
                }
                return false;
            }
            _ => {
                // Gone from the recorded path (moved out of the
                // watched tree, or deleted).
                {
                    let mut idx = shared.index.write().unwrap();
                    let previous_len = idx.entries.len();
                    idx.remove_path(&dir);
                    if idx.entries.len() != previous_len && !is_own_path(&shared.own_paths, &dir) {
                        *removed_by_self = Some(dir.clone());
                    }
                }
                watcher.forget_below(&dir);
                if shared.roots.iter().any(|r| *r == dir) {
                    shared.needs_reconcile.store(true, Ordering::Relaxed);
                }
                return true;
            }
        }
    }
    let path = match ev.path() {
        Some(p) => p,
        None => return false,
    };
    if is_own_path(&shared.own_paths, &path) {
        return false;
    }
    if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
        if ev.is_dir {
            // Walk first (registers watches, reads the current state),
            // then merge under the lock.
            let (mut entries, failures) =
                watched_walk(watcher, Path::new(&path), &shared.own_paths);
            if failures > 0 {
                shared
                    .watch_failures
                    .fetch_add(failures, Ordering::Relaxed);
            }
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
            eprintln!("tutto: inotify init failed: {}", e);
            return;
        }
    };
    reconcile(&shared, &mut watcher);
    shared.watcher_alive.store(true, Ordering::Relaxed);
    let mut last_snapshot = Instant::now();
    let mut last_refresh = Instant::now();
    let mut dirty = false;
    loop {
        if shared.needs_reconcile.swap(false, Ordering::Relaxed) {
            reconcile(&shared, &mut watcher);
            last_refresh = Instant::now();
            last_snapshot = Instant::now();
            dirty = false;
        }
        let events = watcher.poll_events(500);
        shared
            .watched_dirs
            .store(watcher.watched_dirs(), Ordering::Relaxed);
        if !events.is_empty() {
            let overflow = events.iter().any(|e| e.mask & libc::IN_Q_OVERFLOW != 0);
            let time = now_unix();
            let event_records =
                journal::event_records(&events, time, |path| is_own_path(&shared.own_paths, path));
            // A directory deletion can report DELETE_SELF before its
            // parent's DELETE. Both events update the index as usual,
            // but journal the directory once when both are in this batch.
            let named_removals: HashSet<_> = event_records
                .iter()
                .flatten()
                .filter(|record| {
                    record.is_dir && matches!(record.kind, Kind::Deleted | Kind::Renamed)
                })
                .map(|record| record.path.clone())
                .collect();
            let mut records = Vec::new();
            for (ev, record) in events.iter().zip(event_records) {
                let mut removed_by_self = None;
                if apply_event(&shared, &mut watcher, ev, &mut removed_by_self) {
                    dirty = true;
                    shared.events_applied.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(record) = record {
                    records.push(record);
                }
                if let Some(path) = removed_by_self {
                    if !named_removals.contains(path.as_str()) {
                        records.push(Record::new(time, Kind::Deleted, path, true));
                    }
                }
            }
            if !records.is_empty() {
                shared.journal.write().unwrap().append(records, time);
            }
            shared
                .watched_dirs
                .store(watcher.watched_dirs(), Ordering::Relaxed);
            if overflow {
                // reconcile recreates the inotify instance, which
                // discards the stale queue along with the watches.
                reconcile(&shared, &mut watcher);
                shared.watch_overflow.store(false, Ordering::Relaxed);
                dirty = false;
                last_snapshot = Instant::now();
                last_refresh = Instant::now();
            }
        }
        if last_snapshot.elapsed() > Duration::from_secs(30)
            && (dirty || shared.journal.read().unwrap().needs_compaction())
        {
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
