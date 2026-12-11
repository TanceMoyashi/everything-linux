//! The inotify change journal, kept oldest-first in memory and on disk.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::protocol::{RecentResponse, Request};
use crate::watcher::Event;

pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
pub const DEFAULT_MAX_DAYS: u64 = 7;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Created,
    Deleted,
    Renamed,
    Modified,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Modified => "modified",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Record {
    pub time: i64,
    pub kind: Kind,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_path: Option<String>,
    pub is_dir: bool,
}

impl Record {
    pub fn new(time: i64, kind: Kind, path: String, is_dir: bool) -> Self {
        Self {
            time,
            kind,
            path,
            new_path: None,
            is_dir,
        }
    }
}

/// Classify changes before applying the batch. All roots share an
/// inotify instance, so cookies also pair moves between watched roots.
/// Excluded paths are removed before pairing so a move crossing that
/// boundary records only the visible half.
pub fn event_records(
    events: &[Event],
    time: i64,
    excluded: impl Fn(&str) -> bool,
) -> Vec<Option<Record>> {
    let mut from = HashMap::new();
    let mut to = HashMap::new();
    let mut records: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(i, ev)| {
            // The named event on the parent watch covers directory changes.
            let path = ev.path()?;
            if excluded(&path) || ev.mask & libc::IN_Q_OVERFLOW != 0 {
                return None;
            }
            if ev.cookie != 0 {
                if ev.mask & libc::IN_MOVED_FROM != 0 {
                    from.insert(ev.cookie, i);
                }
                if ev.mask & libc::IN_MOVED_TO != 0 {
                    to.insert(ev.cookie, i);
                }
            }
            let kind = if ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                Kind::Created
            } else if ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                Kind::Deleted
            } else if ev.mask & (libc::IN_MODIFY | libc::IN_ATTRIB) != 0 {
                Kind::Modified
            } else {
                return None;
            };
            Some(Record::new(time, kind, path, ev.is_dir))
        })
        .collect();
    for (cookie, old) in from {
        if let Some(&new) = to.get(&cookie) {
            let destination = records[new].take().unwrap();
            let source = records[old].as_mut().unwrap();
            source.kind = Kind::Renamed;
            source.new_path = Some(destination.path);
        }
    }
    records
}

pub struct Journal {
    path: PathBuf,
    records: VecDeque<Record>,
    max_entries: usize,
    max_age: i64,
    needs_compaction: bool,
    unterminated_line: bool,
}

impl Journal {
    pub fn load(path: PathBuf, max_entries: usize, max_days: u64, now: i64) -> Self {
        let mut journal = Self {
            path,
            records: VecDeque::new(),
            max_entries,
            max_age: max_days.saturating_mul(86_400).min(i64::MAX as u64) as i64,
            needs_compaction: false,
            unterminated_line: false,
        };
        if let Err(e) = journal.read(now) {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("tutto: journal load failed: {}", e);
                journal.needs_compaction = true;
            }
        }
        journal
    }

    fn read(&mut self, now: i64) -> io::Result<()> {
        let mut reader = BufReader::new(File::open(&self.path)?);
        let mut line = Vec::new();
        let cutoff = now.saturating_sub(self.max_age);
        // Finish coalescing a record before checking its age. Its first
        // timestamp may have expired even though an update is still fresh.
        let mut tail = None;
        while reader.read_until(b'\n', &mut line)? != 0 {
            self.unterminated_line = !line.ends_with(b"\n");
            self.needs_compaction |= self.unterminated_line;
            match serde_json::from_slice::<Record>(&line) {
                Ok(record) => {
                    if tail.as_mut().is_some_and(|last| coalesce(last, &record)) {
                        self.needs_compaction = true;
                    } else if let Some(previous) = tail.replace(record) {
                        self.push_if_fresh(previous, cutoff);
                    }
                }
                Err(_) => self.needs_compaction = true,
            }
            line.clear();
        }
        if let Some(record) = tail {
            self.push_if_fresh(record, cutoff);
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    fn push_if_fresh(&mut self, record: Record, cutoff: i64) {
        if record.time < cutoff {
            self.needs_compaction = true;
            return;
        }
        self.records.push_back(record);
        if self.records.len() > self.max_entries {
            self.records.pop_front();
            self.needs_compaction = true;
        }
    }

    pub fn append(&mut self, records: Vec<Record>, now: i64) {
        if records.is_empty() {
            return;
        }

        // Filter by time even if the system clock moved backward and
        // timestamps are no longer in observation order.
        let cutoff = now.saturating_sub(self.max_age);
        let previous_len = self.records.len();
        self.records.retain(|record| record.time >= cutoff);
        self.needs_compaction |= self.records.len() != previous_len;

        let mut lines = Vec::new();
        for record in records.into_iter().filter(|record| record.time >= cutoff) {
            let last = self.records.back_mut();
            if let Some(last) = last {
                let previous_time = last.time;
                if coalesce(last, &record) {
                    if last.time != previous_time {
                        write_record(&mut lines, last)
                            .expect("serializing a journal record into memory");
                        self.needs_compaction = true;
                    }
                    continue;
                }
            }
            write_record(&mut lines, &record).expect("serializing a journal record into memory");
            self.push_if_fresh(record, cutoff);
        }
        if !lines.is_empty() {
            if let Err(e) = self.append_lines(&lines) {
                eprintln!("tutto: journal append failed: {}", e);
                self.needs_compaction = true;
                self.unterminated_line = true;
            }
        }
    }

    fn append_lines(&mut self, lines: &[u8]) -> io::Result<()> {
        create_parent(&self.path)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        // Preserve the next record if a crash or a failed write left
        // an incomplete line at the end of the journal.
        if self.unterminated_line {
            file.write_all(b"\n")?;
        }
        file.write_all(lines)?;
        file.flush()?;
        self.unterminated_line = false;
        Ok(())
    }

    pub fn needs_compaction(&self) -> bool {
        self.needs_compaction
    }

    pub fn compact(journal: &RwLock<Self>) -> io::Result<()> {
        // Only the watcher calls append and compact. It cannot append between
        // taking this snapshot and replacing the file, while queries can
        // keep reading the journal during disk I/O.
        let (path, records) = {
            let journal = journal.read().unwrap();
            if !journal.needs_compaction {
                return Ok(());
            }
            (journal.path.clone(), journal.records.clone())
        };
        write_snapshot(&path, &records)?;
        let mut journal = journal.write().unwrap();
        journal.needs_compaction = false;
        journal.unterminated_line = false;
        Ok(())
    }

    pub fn recent(&self, req: &Request, limit: usize, started: Instant) -> RecentResponse {
        let needle = req.query.to_lowercase();
        let matches_path = |path: &str| path.to_lowercase().contains(&needle);
        let mut total = 0;
        let mut results = Vec::new();
        for record in self.records.iter().rev().filter(|record| {
            record.time >= req.since
                && (req.kind.is_empty() || req.kind == record.kind.as_str())
                && (needle.is_empty()
                    || matches_path(&record.path)
                    || record.new_path.as_deref().is_some_and(matches_path))
        }) {
            if total >= req.offset && results.len() < limit {
                results.push(record.clone());
            }
            total += 1;
        }
        RecentResponse {
            ok: true,
            total,
            truncated: total.saturating_sub(req.offset) > results.len(),
            took_ms: started.elapsed().as_secs_f64() * 1000.0,
            results,
        }
    }
}

fn coalesce(last: &mut Record, record: &Record) -> bool {
    if last.kind == Kind::Modified
        && record.kind == Kind::Modified
        && last.path == record.path
        && (0..=60).contains(&record.time.saturating_sub(last.time))
    {
        last.time = record.time;
        return true;
    }
    false
}

fn write_snapshot(path: &Path, records: &VecDeque<Record>) -> io::Result<()> {
    create_parent(path)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let mut writer = BufWriter::new(file);
    for record in records {
        write_record(&mut writer, record)?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn create_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn write_record(mut writer: impl Write, record: &Record) -> io::Result<()> {
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestFile(PathBuf);

    impl TestFile {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!(
                "tutto-journal-{}-{}",
                std::process::id(),
                name
            )))
        }

        fn load(&self, entries: usize, days: u64, now: i64) -> Journal {
            Journal::load(self.0.clone(), entries, days, now)
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn record(time: i64, kind: Kind, path: &str) -> Record {
        Record::new(time, kind, path.into(), false)
    }

    #[test]
    fn append_and_load_enforce_entry_and_age_caps() {
        let file = TestFile::new("caps");
        let mut journal = file.load(2, 1, 1);
        for time in 1..=3 {
            journal.append(vec![record(time, Kind::Created, "/file")], time);
        }
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.records.front().unwrap().time, 2);
        assert!(journal.needs_compaction());

        let now = 86_403;
        journal.append(
            vec![
                record(2, Kind::Created, "/expired"),
                record(now, Kind::Created, "/new"),
            ],
            now,
        );
        let contents = fs::read_to_string(&file.0).unwrap();
        assert!(!contents.contains("/expired"));
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.records.front().unwrap().time, 3);
        assert_eq!(file.load(2, 1, now).records, journal.records);
        assert_eq!(file.load(1, 1, now).records.front().unwrap().time, now);
        Journal::compact(&RwLock::new(journal)).unwrap();
        assert!(!file.load(2, 1, now).needs_compaction());
    }

    #[test]
    fn coalescing_includes_sixty_seconds_and_uses_loaded_tail() {
        let file = TestFile::new("coalescing");
        file.load(10, 1, 100)
            .append(vec![record(100, Kind::Modified, "/a")], 100);
        let mut journal = file.load(10, 1, 160);
        journal.append(vec![record(160, Kind::Modified, "/a")], 160);
        assert_eq!(journal.len(), 1);
        assert_eq!(journal.records.back().unwrap().time, 160);
        let mut journal = file.load(10, 1, 221);
        assert_eq!(journal.records.back().unwrap().time, 160);
        journal.append(vec![record(221, Kind::Modified, "/a")], 221);
        journal.append(vec![record(222, Kind::Modified, "/b")], 222);
        journal.append(vec![record(223, Kind::Modified, "/a")], 223);
        assert_eq!(journal.len(), 4);
        let reloaded = file.load(10, 1, 86_501);
        assert_eq!(reloaded.records, journal.records);
    }

    fn event(dir: &str, name: &str, mask: u32, cookie: u32) -> Event {
        Event {
            dir: dir.into(),
            name: Some(name.into()),
            mask,
            cookie,
            wd: 1,
            is_dir: false,
        }
    }

    #[test]
    fn attributes_are_recorded_only_for_named_events() {
        let mut named = event("/root", "dir", libc::IN_ATTRIB, 0);
        named.is_dir = true;
        let mut nameless = named.clone();
        nameless.dir = "/root/dir".into();
        nameless.name = None;
        assert_eq!(
            event_records(&[nameless, named], 100, |_| false),
            [
                None,
                Some(Record::new(100, Kind::Modified, "/root/dir".into(), true))
            ]
        );
    }

    #[test]
    fn pairs_moves_across_roots_and_classifies_unpaired_moves() {
        let records = event_records(
            &[
                event("/left", "old", libc::IN_MOVED_FROM, 42),
                event("/left", "out", libc::IN_MOVED_FROM, 43),
                event("/right", "new", libc::IN_MOVED_TO, 42),
                event("/right", "in", libc::IN_MOVED_TO, 44),
            ],
            100,
            |_| false,
        )
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        let mut rename = record(100, Kind::Renamed, "/left/old");
        rename.new_path = Some("/right/new".into());
        assert_eq!(
            records,
            [
                rename,
                record(100, Kind::Deleted, "/left/out"),
                record(100, Kind::Created, "/right/in"),
            ]
        );
    }

    #[test]
    fn own_paths_are_excluded_before_pairing() {
        let records = event_records(
            &[
                event("/data", "journal.jsonl.tmp1", libc::IN_MOVED_FROM, 10),
                event("/data", "journal.jsonl", libc::IN_MOVED_TO, 10),
                event("/data", "journal.jsonl", libc::IN_MOVED_FROM, 11),
                event("/data", "visible", libc::IN_MOVED_TO, 11),
            ],
            100,
            |path| path.starts_with("/data/journal.jsonl"),
        );
        assert_eq!(
            records,
            [
                None,
                None,
                None,
                Some(record(100, Kind::Created, "/data/visible"))
            ]
        );
    }

    #[test]
    fn jsonl_roundtrip_survives_corrupt_and_truncated_lines() {
        let file = TestFile::new("roundtrip");
        let first = record(100, Kind::Created, "/nested/file\nname");
        let mut second = record(101, Kind::Renamed, "/old");
        second.new_path = Some("/new".into());
        let mut journal = file.load(10, 1, 100);
        journal.append(vec![first.clone(), second.clone()], 101);
        OpenOptions::new()
            .append(true)
            .open(&file.0)
            .unwrap()
            .write_all(b"\xff\n{\"time\":")
            .unwrap();

        let mut journal = file.load(10, 1, 102);
        assert_eq!(journal.records, [first, second]);
        let third = record(102, Kind::Deleted, "/new");
        journal.append(vec![third.clone()], 102);
        assert_eq!(file.load(10, 1, 102).records, journal.records);
        Journal::compact(&RwLock::new(journal)).unwrap();
        assert_eq!(
            fs::metadata(&file.0).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!file.load(10, 1, 102).needs_compaction());
    }

    #[test]
    fn recent_filters_pages_and_matches_both_rename_paths() {
        let file = TestFile::new("recent");
        let rename = |time, path, dest: &str| {
            let mut record = record(time, Kind::Renamed, path);
            record.new_path = Some(dest.into());
            record
        };
        let mut journal = file.load(10, 1, 105);
        journal.append(
            vec![
                rename(100, "/needle", "/a"),
                rename(101, "/Needle-old", "/b"),
                record(102, Kind::Created, "/needle"),
                rename(103, "/c", "/nowhere"),
                rename(104, "/d", "/NEW-NEEDLE"),
            ],
            104,
        );
        let mut req: Request = serde_json::from_str(
            r#"{"cmd":"recent","since":101,"kind":"renamed","query":"needle"}"#,
        )
        .unwrap();
        let first = journal.recent(&req, 1, Instant::now());
        assert_eq!(first.total, 2);
        assert!(first.truncated);
        assert_eq!(first.results, [rename(104, "/d", "/NEW-NEEDLE")]);

        req.offset = 1;
        let second = journal.recent(&req, 1, Instant::now());
        assert_eq!(second.total, 2);
        assert!(!second.truncated);
        assert_eq!(second.results, [rename(101, "/Needle-old", "/b")]);
    }
}
