//! Keeps the disk light: closed files are compressed, and the oldest are deleted once the
//! family is over its size or age cap. The file being written is never touched.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use flate2::Compression;
use flate2::write::GzEncoder;

/// A set of files that share a prefix and an extension, named so that text order is time
/// order (`journal-2026-12-10.jsonl`, `tandemd-20261210-143000.log`).
#[derive(Debug, Clone, Copy)]
pub struct Family {
    pub prefix: &'static str,
    pub ext: &'static str,
}

pub const JOURNAL: Family = Family {
    prefix: "journal-",
    ext: ".jsonl",
};
pub const TEXT: Family = Family {
    prefix: "tandemd-",
    ext: ".log",
};

impl Family {
    /// Is `name` a plain (`true`) or compressed (`false`) member of the family?
    fn kind(&self, name: &str) -> Option<bool> {
        let rest = name.strip_prefix(self.prefix)?;
        if rest.ends_with(self.ext) && rest.len() > self.ext.len() {
            return Some(true);
        }
        let gz = format!("{}.gz", self.ext);
        (rest.ends_with(&gz) && rest.len() > gz.len()).then_some(false)
    }
}

/// How much a family may keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Total size of the family, the file being written included.
    pub max_bytes: u64,
    pub max_age: Duration,
}

impl Policy {
    pub const fn mb(max_mb: u64, max_age_days: u64) -> Self {
        Self {
            max_bytes: max_mb * 1024 * 1024,
            max_age: Duration::from_secs(max_age_days * 86_400),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub compressed: usize,
    pub deleted: usize,
    pub freed: u64,
}

struct Entry {
    path: PathBuf,
    name: String,
    size: u64,
    modified: SystemTime,
}

/// Compresses the closed files, then deletes by age and by total size, oldest first.
/// `active` is the file the writer holds open: counted for the size, never compressed or
/// deleted. A failure on one file does not stop the others; the first error is returned.
pub fn maintain(
    dir: &Path,
    family: &Family,
    active: Option<&Path>,
    policy: &Policy,
    now: SystemTime,
) -> io::Result<Report> {
    let mut report = Report::default();
    let mut first_error = None;
    let mut note = |r: io::Result<()>| {
        if let Err(e) = r {
            first_error.get_or_insert(e);
        }
    };

    // A compression that died halfway leaves a `.tmp`; the plain file is still there.
    for e in list(dir, |n| {
        n.starts_with(family.prefix) && n.ends_with(".gz.tmp")
    }) {
        note(fs::remove_file(&e.path));
    }
    let is_active = |p: &Path| active.is_some_and(|a| a == p);

    for e in list(dir, |n| family.kind(n) == Some(true)) {
        if is_active(&e.path) {
            continue;
        }
        match compress(&e.path) {
            Ok(()) => report.compressed += 1,
            Err(err) => note(Err(err)),
        }
    }

    let mut files: Vec<Entry> = list(dir, |n| family.kind(n).is_some());
    files.sort_by(|a, b| a.name.cmp(&b.name));
    let mut total: u64 = files.iter().map(|e| e.size).sum();
    // The text log's active file (`tandemd.log`) is outside the family's names but counts.
    if let Some(a) = active
        && !files.iter().any(|e| e.path == a)
    {
        total += fs::metadata(a).map_or(0, |m| m.len());
    }
    let oldest_allowed = now.checked_sub(policy.max_age);
    let mut delete =
        |e: &Entry, total: &mut u64, report: &mut Report| match fs::remove_file(&e.path) {
            Ok(()) => {
                *total = total.saturating_sub(e.size);
                report.deleted += 1;
                report.freed += e.size;
                true
            }
            Err(err) => {
                note(Err(err));
                false
            }
        };
    let mut kept = Vec::new();
    for e in files {
        let too_old = oldest_allowed.is_some_and(|limit| e.modified < limit);
        if !is_active(&e.path) && too_old && delete(&e, &mut total, &mut report) {
            continue;
        }
        kept.push(e);
    }
    for e in kept {
        if total <= policy.max_bytes {
            break;
        }
        if !is_active(&e.path) {
            delete(&e, &mut total, &mut report);
        }
    }
    first_error.map_or(Ok(report), Err)
}

fn list(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<Entry> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(|e| {
        let e = e.ok()?;
        let name = e.file_name().into_string().ok()?;
        if !keep(&name) {
            return None;
        }
        let meta = e.metadata().ok()?;
        meta.is_file().then(|| Entry {
            path: e.path(),
            name,
            size: meta.len(),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        })
    })
    .collect()
}

/// `x` becomes `x.gz`, atomically: written under a temporary name, synced, renamed, and
/// only then is the original removed. The result keeps the original's modification time, so
/// the age cap counts from when the data was written.
pub fn compress(path: &Path) -> io::Result<()> {
    let mut gz = path.as_os_str().to_owned();
    gz.push(".gz");
    let gz = PathBuf::from(gz);
    let mut tmp = gz.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let modified = fs::metadata(path)?.modified()?;
    let result = (|| {
        let mut input = BufReader::new(File::open(path)?);
        let mut out = GzEncoder::new(BufWriter::new(File::create(&tmp)?), Compression::new(6));
        io::copy(&mut input, &mut out)?;
        let file = out.finish()?.into_inner().map_err(|e| e.into_error())?;
        file.set_modified(modified)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &gz)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::remove_file(path)
}

/// Writes `data` gzipped to `out`.
pub fn gzip_to(out: &Path, data: &[u8]) -> io::Result<()> {
    let mut enc = GzEncoder::new(BufWriter::new(File::create(out)?), Compression::new(6));
    enc.write_all(data)?;
    enc.finish()?.flush()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    fn put(dir: &Path, name: &str, bytes: usize, age_days: u64, now: SystemTime) {
        let f = File::create(dir.join(name)).unwrap();
        // Compressible but not trivially so.
        let data: Vec<u8> = (0..bytes).map(|i| b'a' + (i % 7) as u8).collect();
        (&f).write_all(&data).unwrap();
        f.set_modified(now - Duration::from_secs(age_days * 86_400))
            .unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn closed_files_are_compressed_and_the_active_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        put(dir.path(), "journal-2026-12-08.jsonl", 50_000, 2, now);
        put(dir.path(), "journal-2026-12-09.jsonl", 50_000, 1, now);
        let active = dir.path().join("journal-2026-12-10.jsonl");
        put(dir.path(), "journal-2026-12-10.jsonl", 50_000, 0, now);
        let r = maintain(
            dir.path(),
            &JOURNAL,
            Some(&active),
            &Policy::mb(100, 30),
            now,
        )
        .unwrap();
        assert_eq!(r.compressed, 2);
        assert_eq!(
            names(dir.path()),
            [
                "journal-2026-12-08.jsonl.gz",
                "journal-2026-12-09.jsonl.gz",
                "journal-2026-12-10.jsonl"
            ]
        );
        // It decompresses to the original bytes.
        let mut text = Vec::new();
        flate2::read::GzDecoder::new(
            File::open(dir.path().join("journal-2026-12-08.jsonl.gz")).unwrap(),
        )
        .read_to_end(&mut text)
        .unwrap();
        assert_eq!(text.len(), 50_000);
        assert!(
            fs::metadata(dir.path().join("journal-2026-12-08.jsonl.gz"))
                .unwrap()
                .len()
                < 5_000
        );
    }

    #[test]
    fn age_cap_deletes_old_files_but_never_the_active_one() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        put(dir.path(), "journal-2026-10-01.jsonl.gz", 1000, 70, now);
        put(dir.path(), "journal-2026-11-20.jsonl.gz", 1000, 20, now);
        let active = dir.path().join("journal-2026-12-10.jsonl");
        // An active file older than the cap (an agent that never rolled) stays.
        put(dir.path(), "journal-2026-12-10.jsonl", 1000, 40, now);
        let r = maintain(
            dir.path(),
            &JOURNAL,
            Some(&active),
            &Policy::mb(100, 30),
            now,
        )
        .unwrap();
        assert_eq!(r.deleted, 1);
        assert_eq!(
            names(dir.path()),
            ["journal-2026-11-20.jsonl.gz", "journal-2026-12-10.jsonl"]
        );
    }

    #[test]
    fn size_cap_deletes_oldest_first_and_counts_the_active_file() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for (i, d) in ["03", "04", "05", "06"].iter().enumerate() {
            put(
                dir.path(),
                &format!("tandemd-202612{d}-000000.log.gz"),
                1000,
                (4 - i) as u64,
                now,
            );
        }
        let active = dir.path().join("tandemd.log");
        put(dir.path(), "tandemd.log", 1500, 0, now);
        // 4000 closed + 1500 active: three go, the active file's size counts.
        let policy = Policy {
            max_bytes: 2500,
            max_age: Duration::from_secs(86_400 * 30),
        };
        let r = maintain(dir.path(), &TEXT, Some(&active), &policy, now).unwrap();
        assert_eq!(r.deleted, 3);
        assert_eq!(
            names(dir.path()),
            ["tandemd-20261206-000000.log.gz", "tandemd.log"]
        );
    }

    #[test]
    fn a_stale_temporary_from_a_crashed_compression_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        put(dir.path(), "journal-2026-12-01.jsonl", 2000, 5, now);
        put(dir.path(), "journal-2026-12-01.jsonl.gz.tmp", 10, 5, now);
        maintain(dir.path(), &JOURNAL, None, &Policy::mb(100, 30), now).unwrap();
        assert_eq!(names(dir.path()), ["journal-2026-12-01.jsonl.gz"]);
    }

    #[test]
    fn unrelated_files_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        put(dir.path(), "notes.txt", 100, 400, now);
        put(dir.path(), "journal-.jsonl", 100, 400, now);
        let policy = Policy {
            max_bytes: 0,
            max_age: Duration::ZERO,
        };
        let r = maintain(dir.path(), &JOURNAL, None, &policy, now).unwrap();
        assert_eq!(r, Report::default());
        assert_eq!(names(dir.path()), ["journal-.jsonl", "notes.txt"]);
    }
}
