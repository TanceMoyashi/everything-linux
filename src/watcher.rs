//! inotify wrapper: recursive directory watches and event decoding.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

#[derive(Debug, Clone)]
pub struct Event {
    /// watch descriptor the event arrived on
    pub wd: i32,
    /// directory path as recorded for `wd` at decode time. For
    /// *_SELF events this may be stale by the time the event is
    /// applied (the directory can have been renamed again); resolve
    /// through `Watcher::dir_for_wd` at apply time instead.
    pub dir: String,
    pub name: Option<String>,
    pub mask: u32,
    pub is_dir: bool,
}

impl Event {
    pub fn path(&self) -> Option<String> {
        self.name.as_ref().map(|n| join_path(&self.dir, n))
    }
}

/// Join a directory and a name without producing `//name` for `/`.
pub fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{}{}", dir, name)
    } else {
        format!("{}/{}", dir, name)
    }
}

/// (dev, ino) identity of a watched directory. Paths can be reused
/// by a different directory after a rename; the inode cannot.
pub type DirKey = (u64, u64);

pub struct Watcher {
    fd: i32,
    wd_to_dir: HashMap<i32, (String, DirKey)>,
    dir_to_wd: HashMap<String, i32>,
}

impl Watcher {
    pub fn new() -> std::io::Result<Watcher> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Watcher {
            fd,
            wd_to_dir: HashMap::new(),
            dir_to_wd: HashMap::new(),
        })
    }

    pub fn watched_dirs(&self) -> usize {
        self.wd_to_dir.len()
    }

    pub fn dir_for_wd(&self, wd: i32) -> Option<String> {
        self.wd_to_dir.get(&wd).map(|(p, _)| p.clone())
    }

    pub fn entry_for_wd(&self, wd: i32) -> Option<(String, DirKey)> {
        self.wd_to_dir.get(&wd).cloned()
    }

    /// Drop all bookkeeping without touching kernel watches. Used
    /// before a full re-walk (e.g. after a queue overflow, where
    /// IN_IGNORED events may have been lost): the re-walk re-registers
    /// every directory it finds, and `inotify_add_watch` on an
    /// already-watched inode simply returns its existing wd.
    pub fn clear_maps(&mut self) {
        self.wd_to_dir.clear();
        self.dir_to_wd.clear();
    }

    pub fn add_watch(&mut self, dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let key = dir.to_string_lossy().into_owned();
        if self.dir_to_wd.contains_key(&key) {
            return true;
        }
        let idkey: DirKey = match std::fs::symlink_metadata(dir) {
            Ok(md) => (md.dev(), md.ino()),
            Err(_) => return false,
        };
        let cs = match CString::new(dir.as_os_str().as_bytes()) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let wd = unsafe { libc::inotify_add_watch(self.fd, cs.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            return false;
        }
        // The kernel returns the existing wd when the inode is already
        // watched under another path (renames, bind mounts). The watch
        // follows the inode, so the newest path wins and the stale
        // alias is dropped from the reverse map.
        if let Some((old, _)) = self.wd_to_dir.insert(wd, (key.clone(), idkey)) {
            if old != key {
                self.dir_to_wd.remove(&old);
            }
        }
        self.dir_to_wd.insert(key, wd);
        true
    }

    /// Recreate the inotify instance: closing the fd destroys every
    /// kernel watch and the pending event queue with it. Used by
    /// reconcile: watches on subtrees that moved out of the roots
    /// (whose events were never processed) are invisible to our maps,
    /// so removing watches one by one cannot reach them — only a
    /// fresh instance guarantees a clean slate. The caller re-walks
    /// and re-registers everything immediately afterwards.
    pub fn recreate(&mut self) -> std::io::Result<()> {
        let nfd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if nfd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe {
            libc::close(self.fd);
        }
        self.fd = nfd;
        self.clear_maps();
        Ok(())
    }

    pub fn add_watches(&mut self, dirs: &[PathBuf]) -> usize {
        let mut added = 0;
        for d in dirs {
            if self.add_watch(d) {
                added += 1;
            }
        }
        added
    }

    /// Forget watches at or below `dir` (the kernel drops watches of
    /// deleted directories itself; this only cleans our bookkeeping).
    pub fn forget_below(&mut self, dir: &str) {
        let prefix = format!("{}/", dir);
        let doomed: Vec<String> = self
            .dir_to_wd
            .keys()
            .filter(|k| k.as_str() == dir || k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in doomed {
            if let Some(wd) = self.dir_to_wd.remove(&k) {
                self.wd_to_dir.remove(&wd);
                unsafe {
                    libc::inotify_rm_watch(self.fd, wd);
                }
            }
        }
    }

    fn forget_wd(&mut self, wd: i32) {
        if let Some((dir, _)) = self.wd_to_dir.remove(&wd) {
            self.dir_to_wd.remove(&dir);
        }
    }

    /// Wait up to `timeout_ms` for events; returns decoded events
    /// (empty on timeout). IN_IGNORED bookkeeping is handled internally.
    pub fn poll_events(&mut self, timeout_ms: i32) -> Vec<Event> {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc <= 0 || pfd.revents & libc::POLLIN == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; 64 * 1024];
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut off = 0usize;
        let total = n as usize;
        while off + 16 <= total {
            let wd = i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
            let mask = u32::from_ne_bytes(buf[off + 4..off + 8].try_into().unwrap());
            let len = u32::from_ne_bytes(buf[off + 12..off + 16].try_into().unwrap()) as usize;
            let name = if len > 0 {
                let raw = &buf[off + 16..off + 16 + len];
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                Some(String::from_utf8_lossy(&raw[..end]).into_owned())
            } else {
                None
            };
            if mask & libc::IN_Q_OVERFLOW != 0 {
                out.push(Event {
                    wd,
                    dir: String::new(),
                    name: None,
                    mask,
                    is_dir: false,
                });
            } else if mask & libc::IN_IGNORED != 0 {
                self.forget_wd(wd);
            } else if let Some((dir, _)) = self.wd_to_dir.get(&wd) {
                out.push(Event {
                    wd,
                    dir: dir.clone(),
                    name,
                    mask,
                    is_dir: mask & libc::IN_ISDIR != 0,
                });
            }
            off += 16 + len;
        }
        out
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}
