//! The filename index: entries, tree walking, snapshot persistence, search.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::query::Query;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: String,
    /// lowercase copy of `path`, kept for case-insensitive scanning
    pub lower: String,
    pub size: u64,
    pub mtime: i64,
    pub is_dir: bool,
}

impl Entry {
    pub fn new(path: String, size: u64, mtime: i64, is_dir: bool) -> Self {
        let lower = path.to_lowercase();
        Self {
            path,
            lower,
            size,
            mtime,
            is_dir,
        }
    }

    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// Extension without the dot, lowercased ("" when none).
    ///
    /// Computed from the original-case name and folded afterwards:
    /// slicing the pre-folded `lower` copy by byte offsets taken from
    /// the original string is unsafe, because Unicode case folding can
    /// change byte lengths (e.g. `K` -> `k`, `İ` -> `i̇`).
    pub fn ext_lower(&self) -> String {
        let name = self.name();
        match name.rfind('.') {
            Some(0) | None => String::new(),
            Some(i) => name[i + 1..].to_lowercase(),
        }
    }

    /// Build an entry from filesystem metadata (does not follow symlinks
    /// for the dir decision: a symlink to a dir is indexed as a file).
    pub fn from_fs(path: &Path) -> Option<Entry> {
        let md = fs::symlink_metadata(path).ok()?;
        let ft = md.file_type();
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Some(Entry::new(
            path.to_string_lossy().into_owned(),
            md.len(),
            mtime,
            ft.is_dir(),
        ))
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Walk one root, returning (entries, directories-including-root).
/// Unreadable directories are skipped silently (counted in `errors`).
/// Symlinks are not followed. This is the watch-less build path used
/// by `Index::build` (kept for tests and as a utility); the daemon
/// itself walks with `watched_walk` so watches come first.
#[allow(dead_code)]
pub fn walk_root(root: &Path) -> (Vec<Entry>, Vec<PathBuf>, u64) {
    let mut entries = Vec::new();
    let mut dirs = Vec::new();
    let mut errors = 0u64;
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(root.to_path_buf());
    while let Some(d) = queue.pop_front() {
        dirs.push(d.clone());
        // Note: the entry for `d` itself (when it is not the root) was
        // already added by its parent's read_dir pass below.
        let rd = match fs::read_dir(&d) {
            Ok(r) => r,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let is_dir = ent.file_type().map(|f| f.is_dir()).unwrap_or(false);
            if let Some(e) = Entry::from_fs(&p) {
                entries.push(e);
            }
            if is_dir {
                queue.push_back(p);
            }
        }
    }
    (entries, dirs, errors)
}

#[derive(Clone, Debug, Default)]
pub struct Index {
    pub entries: Vec<Entry>,
    pub roots: Vec<String>,
    /// unix time when the in-memory index was last fully reconciled
    pub built_unix: i64,
}

pub struct SearchOutcome {
    pub total: usize,
    pub results: Vec<Entry>,
}

impl Index {
    /// Full build over all roots (watch-less; see `walk_root`).
    #[allow(dead_code)]
    pub fn build(roots: &[String]) -> Index {
        let mut idx = Index {
            entries: Vec::new(),
            roots: roots.to_vec(),
            built_unix: now_unix(),
        };
        for r in roots {
            let (entries, _dirs, _err) = walk_root(Path::new(r));
            idx.entries.extend(entries);
        }
        idx.dedup_entries();
        idx
    }

    pub fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
    }

    /// Sort and drop duplicate paths (possible when roots overlap).
    pub fn dedup_entries(&mut self) {
        self.sort_entries();
        self.entries.dedup_by(|a, b| a.path == b.path);
    }

    /// Insert or replace the entry for `path` from the filesystem.
    /// Returns false when the path no longer exists.
    pub fn upsert_path(&mut self, path: &Path) -> bool {
        let key = path.to_string_lossy().into_owned();
        match Entry::from_fs(path) {
            Some(e) => {
                if let Some(slot) = self.entries.iter_mut().find(|x| x.path == key) {
                    *slot = e;
                } else {
                    self.entries.push(e);
                }
                true
            }
            None => {
                self.remove_path(&key);
                false
            }
        }
    }

    /// Remove `path` and, if it was a directory, everything below it.
    pub fn remove_path(&mut self, path: &str) {
        let prefix = format!("{}/", path);
        self.entries
            .retain(|e| e.path != path && !e.path.starts_with(&prefix));
    }

    /// Replace everything at or below `dir` with freshly walked
    /// `entries` (which must include the entry for `dir` itself when it
    /// exists). The walk itself happens outside the index lock, in the
    /// daemon, so disk I/O never blocks searches.
    pub fn replace_subtree(&mut self, dir: &str, entries: Vec<Entry>) {
        self.remove_path(dir);
        self.entries.extend(entries);
    }

    pub fn search(&self, q: &Query, limit: usize, offset: usize) -> SearchOutcome {
        let mut total = 0usize;
        let mut results = Vec::new();
        for e in &self.entries {
            if q.matches(e) {
                if total >= offset && results.len() < limit {
                    results.push(e.clone());
                }
                total += 1;
            }
        }
        SearchOutcome { total, results }
    }

    // ---- snapshot persistence -------------------------------------------
    // Binary format (all integers little-endian):
    //   magic "EVLX" u8 version=1
    //   u32 root_count, per root: u32 len + utf8 bytes
    //   i64 built_unix
    //   u64 entry_count, per entry: u32 path_len + path bytes,
    //     u64 size, i64 mtime, u8 is_dir
    pub fn save(&self, file: &Path) -> io::Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(self.entries.len() * 48);
        buf.extend_from_slice(b"EVLX");
        buf.push(1u8);
        buf.extend_from_slice(&(self.roots.len() as u32).to_le_bytes());
        for r in &self.roots {
            buf.extend_from_slice(&(r.len() as u32).to_le_bytes());
            buf.extend_from_slice(r.as_bytes());
        }
        buf.extend_from_slice(&self.built_unix.to_le_bytes());
        buf.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for e in &self.entries {
            buf.extend_from_slice(&(e.path.len() as u32).to_le_bytes());
            buf.extend_from_slice(e.path.as_bytes());
            buf.extend_from_slice(&e.size.to_le_bytes());
            buf.extend_from_slice(&e.mtime.to_le_bytes());
            buf.push(e.is_dir as u8);
        }
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        // Unique tmp name per process (two daemons sharing a data dir
        // must not corrupt each other's snapshot) and owner-only mode:
        // the snapshot lists every indexed path on the machine. The
        // name is `<file>.tmp<PID>` — the daemon's event filter and
        // walk filter recognise exactly this `.tmp` prefix.
        let tmp = {
            let mut os = file.as_os_str().to_owned();
            os.push(format!(".tmp{}", std::process::id()));
            PathBuf::from(os)
        };
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            // mode() only applies at creation; enforce it also when a
            // leftover tmp file from an earlier run is reused.
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, file)?;
        Ok(())
    }

    pub fn load(file: &Path) -> io::Result<Index> {
        // Cap the read: a corrupt or hostile snapshot must not exhaust
        // memory before we can validate it.
        const MAX_SNAPSHOT: u64 = 512 * 1024 * 1024;
        let mut data = Vec::new();
        let read = fs::File::open(file)?
            .take(MAX_SNAPSHOT + 1)
            .read_to_end(&mut data)?;
        if read as u64 > MAX_SNAPSHOT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot too large",
            ));
        }
        let mut cur = Cursor { data: &data, pos: 0 };
        if cur.take(4)? != b"EVLX" || cur.u8()? != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad snapshot"));
        }
        // Sanity-check counts against the bytes that remain before
        // trusting them. A root needs at least 4 (len) bytes; an
        // entry at least 4+8+8+1 = 21 bytes. Even a count that passes
        // is never trusted as an allocation size: preallocation is
        // capped, and the Vec grows as records actually parse, so a
        // header-valid but hostile file cannot force a huge
        // allocation ahead of the bytes it contains.
        let nroots = usize::try_from(cur.u32()?).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "snapshot root count overflow")
        })?;
        if nroots > cur.remaining() / 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot root count out of range",
            ));
        }
        let mut roots = Vec::with_capacity(nroots.min(4096));
        for _ in 0..nroots {
            let len = cur.u32()? as usize;
            roots.push(strict_utf8(cur.take(len)?)?);
        }
        let built_unix = cur.i64()?;
        let n = usize::try_from(cur.u64()?).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "snapshot entry count overflow")
        })?;
        if n > cur.remaining() / 21 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot entry count out of range",
            ));
        }
        let mut entries = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let len = cur.u32()? as usize;
            let path = strict_utf8(cur.take(len)?)?;
            let size = cur.u64()?;
            let mtime = cur.i64()?;
            let is_dir = match cur.u8()? {
                0 => false,
                1 => true,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "snapshot is_dir out of range",
                    ))
                }
            };
            entries.push(Entry::new(path, size, mtime, is_dir));
        }
        if cur.pos != data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot has trailing bytes",
            ));
        }
        Ok(Index {
            entries,
            roots,
            built_unix,
        })
    }
}

fn strict_utf8(bytes: &[u8]) -> io::Result<String> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "snapshot path not UTF-8"))
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "snapshot offset"))?;
        if end > self.data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "snapshot"));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_index() -> Index {
        Index {
            entries: vec![
                Entry::new("/home/u/a.rs".into(), 10, 100, false),
                Entry::new("/home/u/dir".into(), 0, 100, true),
                Entry::new("/home/u/dir/b.rs".into(), 20, 200, false),
                Entry::new("/home/u/dir/c.txt".into(), 30, 300, false),
            ],
            roots: vec!["/home/u".into()],
            built_unix: 42,
        }
    }

    #[test]
    fn remove_path_removes_subtree() {
        let mut idx = sample_index();
        idx.remove_path("/home/u/dir");
        assert_eq!(idx.entries.len(), 1);
        assert_eq!(idx.entries[0].path, "/home/u/a.rs");
    }

    #[test]
    fn search_limit_and_total() {
        let idx = sample_index();
        let q = crate::query::parse("rs", false, false).unwrap();
        let out = idx.search(&q, 1, 0);
        assert_eq!(out.total, 2);
        assert_eq!(out.results.len(), 1);
        let out2 = idx.search(&q, 10, 1);
        assert_eq!(out2.results.len(), 1);
        assert_eq!(out2.results[0].path, "/home/u/dir/b.rs");
    }

    #[test]
    fn snapshot_roundtrip() {
        let idx = sample_index();
        let f = std::env::temp_dir().join("evlx-test-snapshot.bin");
        idx.save(&f).unwrap();
        let back = Index::load(&f).unwrap();
        assert_eq!(back.entries, idx.entries);
        assert_eq!(back.roots, idx.roots);
        assert_eq!(back.built_unix, 42);
        let _ = fs::remove_file(&f);
    }

    #[test]
    fn snapshot_rejects_absurd_counts() {
        // header + 0 roots + built + entry_count = u64::MAX, no payload
        let mut data = Vec::new();
        data.extend_from_slice(b"EVLX");
        data.push(1u8);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0i64.to_le_bytes());
        data.extend_from_slice(&u64::MAX.to_le_bytes());
        let f = std::env::temp_dir().join("evlx-test-corrupt.bin");
        fs::write(&f, &data).unwrap();
        assert!(Index::load(&f).is_err());
        let _ = fs::remove_file(&f);
    }

    #[test]
    fn build_walks_temp_tree_without_duplicates() {
        let base = std::env::temp_dir().join("evlx-test-tree");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub")).unwrap();
        fs::write(base.join("a.txt"), b"x").unwrap();
        fs::write(base.join("sub/b.txt"), b"y").unwrap();
        let idx = Index::build(&[base.to_string_lossy().into_owned()]);
        let paths: Vec<&str> = idx.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths.len(), 3, "entries: {:?}", paths);
        assert!(paths.iter().filter(|p| p.ends_with("sub")).count() == 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn build_merges_disjoint_and_overlapping_roots() {
        let base = std::env::temp_dir().join(format!("tutto-roots-{}", std::process::id()));
        let left = base.join("left");
        let nested = left.join("nested");
        let right = base.join("right");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&right).unwrap();
        fs::write(nested.join("a.txt"), b"a").unwrap();
        fs::write(right.join("b.txt"), b"b").unwrap();
        let mut roots = vec![
            left.to_string_lossy().into_owned(),
            right.to_string_lossy().into_owned(),
        ];
        let disjoint = Index::build(&roots);
        assert_eq!(disjoint.entries.len(), 3);
        assert!(disjoint
            .entries
            .iter()
            .any(|e| e.path == nested.join("a.txt").to_string_lossy()));
        assert!(disjoint
            .entries
            .iter()
            .any(|e| e.path == right.join("b.txt").to_string_lossy()));

        roots.push(nested.to_string_lossy().into_owned());
        assert_eq!(Index::build(&roots).entries, disjoint.entries);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ext_lower_cases() {
        assert_eq!(Entry::new("/a/B.TAR.GZ".into(), 0, 0, false).ext_lower(), "gz");
        assert_eq!(Entry::new("/a/.bashrc".into(), 0, 0, false).ext_lower(), "");
        assert_eq!(Entry::new("/a/noext".into(), 0, 0, false).ext_lower(), "");
    }

    #[test]
    fn ext_lower_unicode_no_panic() {
        // Case folding changes byte lengths for these names; ext
        // extraction must not slice at stale offsets.
        assert_eq!(Entry::new("/é/K.rs".into(), 0, 0, false).ext_lower(), "rs");
        assert_eq!(Entry::new("/a.İİ".into(), 0, 0, false).ext_lower(), "i\u{307}i\u{307}");
        assert_eq!(Entry::new("/é/ファイル.rs".into(), 0, 0, false).ext_lower(), "rs");
    }
}
