//! The text log's file (T-376): `tandemd.log` rolls every UTC day and every 16 MB into
//! `tandemd-<yyyymmdd>-<hhmmss>.log` (named by when its last line was written), the closed
//! ones are gzipped, and the whole family is trimmed by size and age, oldest first.
//!
//! The file used to grow for ever. The writer thread of [`crate::logging`] owns this and is
//! the only one that touches it, so no locking is needed around the file itself.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use tandem_journal::clock;
use tandem_journal::retention::{self, Policy, TEXT};

pub const FILE: &str = "tandemd.log";
/// A file this big is rolled even within a day: one noisy hour must not make a 100 MB file.
pub const MAX_FILE: u64 = 16 * 1024 * 1024;

/// What the text logs may keep; `logging::set_retention` changes it once the configuration
/// is read.
pub fn policy() -> &'static Mutex<Policy> {
    static POLICY: Mutex<Policy> = Mutex::new(Policy::mb(100, 30));
    &POLICY
}

fn current_policy() -> Policy {
    *policy().lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct RollingFile {
    dir: PathBuf,
    path: PathBuf,
    file: File,
    day: String,
    size: u64,
    max_file: u64,
    busy: Arc<AtomicBool>,
}

impl RollingFile {
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::open_with(dir, MAX_FILE)
    }

    fn open_with(dir: &Path, max_file: u64) -> io::Result<Self> {
        let path = dir.join(FILE);
        // A file left by yesterday's process (or by an older Tandem that never rolled) goes
        // to its own name now, so today's file only holds today.
        let now = clock::now_ms();
        let (day, size) = match fs::metadata(&path) {
            Ok(m) if m.len() > 0 => {
                let modified = modified_ms(&m);
                if clock::date(modified) != clock::date(now) || m.len() >= max_file {
                    roll_file(&path, modified)?;
                    (clock::date(now), 0)
                } else {
                    (clock::date(modified), m.len())
                }
            }
            _ => (clock::date(now), 0),
        };
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let this = Self {
            dir: dir.to_owned(),
            path,
            file,
            day,
            size,
            max_file,
            busy: Arc::new(AtomicBool::new(false)),
        };
        this.maintain();
        Ok(this)
    }

    fn due(&self, now: u64, incoming: usize) -> bool {
        self.size > 0
            && (clock::date(now) != self.day || self.size + incoming as u64 > self.max_file)
    }

    fn roll(&mut self, now: u64) -> io::Result<()> {
        self.file.flush()?;
        let last = fs::metadata(&self.path).map_or(now, |m| modified_ms(&m));
        roll_file(&self.path, last)?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.day = clock::date(now);
        self.size = 0;
        self.maintain();
        Ok(())
    }

    /// Compresses and trims on a thread of its own: gzip of 16 MB takes a moment.
    fn maintain(&self) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let (dir, active, busy) = (self.dir.clone(), self.path.clone(), self.busy.clone());
        let spawned = std::thread::Builder::new()
            .name("tandem-log-retention".into())
            .spawn({
                let busy = busy.clone();
                move || {
                    let r = retention::maintain(
                        &dir,
                        &TEXT,
                        Some(&active),
                        &current_policy(),
                        SystemTime::now(),
                    );
                    busy.store(false, Ordering::SeqCst);
                    match r {
                        Ok(rep) if rep.compressed + rep.deleted > 0 => tracing::info!(
                            "log retention: {} files compressed, {} deleted ({} bytes freed)",
                            rep.compressed,
                            rep.deleted,
                            rep.freed
                        ),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("log retention failed: {e}"),
                    }
                }
            });
        if spawned.is_err() {
            busy.store(false, Ordering::SeqCst);
        }
    }
}

fn modified_ms(m: &fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or_else(clock::now_ms, |d| {
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `tandemd.log` becomes `tandemd-<last write>.log`; a second file in the same second gets
/// the next free second, so nothing is ever overwritten.
fn roll_file(path: &Path, last_write_ms: u64) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut at = last_write_ms;
    loop {
        let name = format!("{}{}{}", TEXT.prefix, clock::compact(at), TEXT.ext);
        let to = dir.join(&name);
        if !to.exists() && !dir.join(format!("{name}.gz")).exists() {
            return fs::rename(path, to);
        }
        at += 1000;
    }
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let now = clock::now_ms();
        if self.due(now, buf.len()) {
            // A failed roll keeps writing to the old file: a line is worth more than the cap.
            let _ = self.roll(now);
        }
        let n = self.file.write(buf)?;
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// macOS only, at startup: launchd's `StandardOutPath` is `~/Library/Logs/Tandem/tandemd.log`
/// and used to receive a copy of everything the agent wrote, for ever. What is there moves
/// into the log directory as a rolled file (so retention gzips and trims it) and the old file is
/// emptied in place, since launchd keeps it open. Returns the bytes moved.
pub fn migrate_legacy(legacy: &Path, log_dir: &Path) -> io::Result<u64> {
    let meta = match fs::metadata(legacy) {
        Ok(m) if m.len() > 0 => m,
        _ => return Ok(0),
    };
    let mut at = modified_ms(&meta);
    let to = loop {
        let name = format!("{}{}-legacy{}", TEXT.prefix, clock::compact(at), TEXT.ext);
        let to = log_dir.join(name);
        if !to.exists() {
            break to;
        }
        at += 1000;
    };
    let copied = fs::copy(legacy, &to)?;
    // The copy first, the truncation after: a crash in between duplicates, never loses.
    OpenOptions::new().write(true).open(legacy)?.set_len(0)?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    fn wait_for(dir: &Path, f: impl Fn(&[String]) -> bool) {
        for _ in 0..200 {
            if f(&names(dir)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("timed out; files: {:?}", names(dir));
    }

    #[test]
    fn a_file_from_a_previous_day_is_rolled_at_start_and_then_compressed() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(FILE);
        fs::write(&old, "yesterday\n").unwrap();
        let two_days_ago = SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();
        let mut f = RollingFile::open(dir.path()).unwrap();
        f.write_all(b"today\n").unwrap();
        wait_for(dir.path(), |n| n.iter().any(|x| x.ends_with(".log.gz")));
        assert_eq!(
            fs::read_to_string(dir.path().join(FILE)).unwrap(),
            "today\n"
        );
        let gz = names(dir.path())
            .into_iter()
            .find(|n| n.ends_with(".log.gz"))
            .unwrap();
        assert!(gz.starts_with("tandemd-") && gz.len() > 20, "{gz}");
    }

    #[test]
    fn a_file_over_the_size_rolls_within_the_day_and_keeps_every_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RollingFile::open_with(dir.path(), 100).unwrap();
        for i in 0..20 {
            f.write_all(format!("line number {i:04} with padding......\n").as_bytes())
                .unwrap();
        }
        f.flush().unwrap();
        wait_for(dir.path(), |n| n.len() >= 3);
        // Let the background pass end, then compress what it left, so nothing moves while
        // the files are read.
        while f.busy.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        retention::maintain(
            dir.path(),
            &TEXT,
            Some(&dir.path().join(FILE)),
            &current_policy(),
            SystemTime::now(),
        )
        .unwrap();
        // Every line is in exactly one file, rolled files compressed or not.
        let mut all = String::new();
        let mut files: Vec<PathBuf> = names(dir.path())
            .into_iter()
            .map(|n| dir.path().join(n))
            .collect();
        files.sort();
        for p in files {
            all.push_str(&String::from_utf8(tandem_journal::query::read_all(&p).unwrap()).unwrap());
        }
        for i in 0..20 {
            assert_eq!(all.matches(&format!("line number {i:04}")).count(), 1);
        }
    }

    #[test]
    fn the_legacy_launchd_file_moves_into_the_log_dir_and_is_emptied() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("legacy.log");
        let logs = root.path().join("logs");
        fs::create_dir(&logs).unwrap();
        fs::write(&legacy, "old line 1\nold line 2\n").unwrap();
        assert_eq!(migrate_legacy(&legacy, &logs).unwrap(), 22);
        assert_eq!(fs::metadata(&legacy).unwrap().len(), 0);
        let moved = names(&logs);
        assert_eq!(moved.len(), 1);
        assert!(moved[0].ends_with("-legacy.log"), "{moved:?}");
        assert_eq!(
            fs::read_to_string(logs.join(&moved[0])).unwrap(),
            "old line 1\nold line 2\n"
        );
        // Nothing to do the second time, nor when it never existed.
        assert_eq!(migrate_legacy(&legacy, &logs).unwrap(), 0);
        assert_eq!(migrate_legacy(&root.path().join("none"), &logs).unwrap(), 0);
    }
}
