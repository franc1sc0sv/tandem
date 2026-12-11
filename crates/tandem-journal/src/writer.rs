//! The journal's writer: a thread of its own that appends one JSON line per record to the
//! day's file.
//!
//! Unlike the text log (T-367), nothing is dropped to keep a producer fast: the queue is a
//! large reserve and a producer facing a full queue waits a bounded time for room. Only if
//! that time runs out is the record lost, and then it is counted and the next thing written
//! is a `journal_gap` record saying how many. The sequence number is assigned by the writer,
//! so inside one boot it is gap-free: a hole in `seq` means that part of the file was lost
//! (a torn write after a crash, a deleted file), a `journal_gap` means the queue overflowed.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::clock;
use crate::retention::{self, JOURNAL, Policy};

/// Records waiting for the writer. At ~250 bytes each this is tens of MB only if the disk
/// stopped for good; normally the queue is empty.
pub const DEFAULT_QUEUE: usize = 131_072;
/// How long a producer waits for room before it gives up on one record.
const DEFAULT_WAIT: Duration = Duration::from_millis(5);
/// Unsynced records are made durable at least this often.
const SYNC_EVERY: Duration = Duration::from_secs(2);
/// Retention runs at least this often (and at each day change).
const MAINTAIN_EVERY: Duration = Duration::from_secs(3600);
/// What `record_durable` and `flush` wait for the disk.
const DURABLE_WAIT: Duration = Duration::from_secs(2);
/// A disk that refuses writes keeps this much in memory; past it, lines are counted lost.
const STUCK_BUFFER: usize = 8 * 1024 * 1024;
const BATCH: usize = 4096;

/// Events written often and never worth a `fsync` of their own.
pub fn is_periodic(event: &str) -> bool {
    matches!(
        event,
        "latency.summary" | "latency.slow" | "link.clock" | "journal_gap"
    )
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Where `journal-YYYY-MM-DD.jsonl` live.
    pub dir: PathBuf,
    pub machine: String,
    pub os: String,
    pub version: String,
    pub queue: usize,
    pub wait: Duration,
    pub policy: Policy,
}

impl Config {
    pub fn new(dir: impl Into<PathBuf>, machine: &str, os: &str, version: &str) -> Self {
        Self {
            dir: dir.into(),
            machine: machine.into(),
            os: os.into(),
            version: version.into(),
            queue: DEFAULT_QUEUE,
            wait: DEFAULT_WAIT,
            policy: Policy::mb(200, 30),
        }
    }
}

struct Pending {
    ts_ms: u64,
    mono_ns: u64,
    event: String,
    fields: Value,
    ack: Option<SyncSender<()>>,
}

enum Msg {
    Rec(Pending),
    Flush(SyncSender<()>),
    Stop,
}

struct Ident {
    machine: String,
    os: String,
}

struct Shared {
    boot: String,
    version: String,
    ident: Mutex<Ident>,
    policy: Mutex<Policy>,
    /// Records that found the queue full for longer than `wait`, not yet reported.
    dropped: AtomicU64,
    lost_total: AtomicU64,
    written: AtomicU64,
    maintaining: AtomicBool,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal")
            .field("dir", &self.dir)
            .field("boot", &self.shared.boot)
            .finish_non_exhaustive()
    }
}

pub struct Journal {
    tx: SyncSender<Msg>,
    shared: Arc<Shared>,
    start: Instant,
    wait: Duration,
    dir: PathBuf,
    join: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The id of one run of the agent: 8 random bytes in hex.
fn boot_id() -> String {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        b = clock::now_ms().to_le_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn file_name(date: &str) -> String {
    format!("{}{date}{}", JOURNAL.prefix, JOURNAL.ext)
}

impl Journal {
    pub fn open(cfg: Config) -> io::Result<Self> {
        fs::create_dir_all(&cfg.dir)?;
        let shared = Arc::new(Shared {
            boot: boot_id(),
            version: cfg.version.clone(),
            ident: Mutex::new(Ident {
                machine: cfg.machine.clone(),
                os: cfg.os.clone(),
            }),
            policy: Mutex::new(cfg.policy),
            dropped: AtomicU64::new(0),
            lost_total: AtomicU64::new(0),
            written: AtomicU64::new(0),
            maintaining: AtomicBool::new(false),
        });
        let mut writer = Writer::new(cfg.dir.clone(), shared.clone());
        // Opening now makes an unwritable directory an error here, not a silent loss later.
        writer.roll(&clock::date(clock::now_ms()))?;
        let (tx, rx) = mpsc::sync_channel(cfg.queue.max(1));
        let join = std::thread::Builder::new()
            .name("tandem-journal".into())
            .spawn(move || writer.run(&rx))?;
        Ok(Self {
            tx,
            shared,
            start: Instant::now(),
            wait: cfg.wait,
            dir: cfg.dir,
            join: Mutex::new(Some(join)),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn boot(&self) -> &str {
        &self.shared.boot
    }

    /// The machine's side and system, once the configuration says them.
    pub fn set_identity(&self, machine: &str, os: &str) {
        let mut i = lock(&self.shared.ident);
        machine.clone_into(&mut i.machine);
        os.clone_into(&mut i.os);
    }

    pub fn set_policy(&self, policy: Policy) {
        *lock(&self.shared.policy) = policy;
    }

    /// Records lost because the queue stayed full (0 in any healthy run).
    pub fn lost(&self) -> u64 {
        self.shared.lost_total.load(Ordering::Relaxed)
    }

    /// Records the writer has put in the file.
    pub fn written(&self) -> u64 {
        self.shared.written.load(Ordering::Relaxed)
    }

    pub fn record(&self, event: &str, fields: Value) {
        self.submit(event, fields, None);
    }

    /// Returns once the record is on disk (synced), or after a couple of seconds. For what
    /// may be the last thing the process does: a panic, an exit.
    pub fn record_durable(&self, event: &str, fields: Value) {
        let (ack, wait) = mpsc::sync_channel(1);
        if self.submit(event, fields, Some(ack)) {
            let _ = wait.recv_timeout(DURABLE_WAIT);
        }
    }

    /// Waits (bounded) until everything queued so far is on disk.
    pub fn flush(&self) {
        let (ack, wait) = mpsc::sync_channel(1);
        if self.send_within(Msg::Flush(ack), DURABLE_WAIT) {
            let _ = wait.recv_timeout(DURABLE_WAIT);
        }
    }

    fn submit(&self, event: &str, fields: Value, ack: Option<SyncSender<()>>) -> bool {
        let p = Pending {
            ts_ms: clock::now_ms(),
            mono_ns: u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX),
            event: event.to_owned(),
            fields,
            ack,
        };
        let wait = if p.ack.is_some() {
            DURABLE_WAIT
        } else {
            self.wait
        };
        let sent = self.send_within(Msg::Rec(p), wait);
        if !sent {
            self.shared.dropped.fetch_add(1, Ordering::SeqCst);
            self.shared.lost_total.fetch_add(1, Ordering::SeqCst);
        }
        sent
    }

    fn send_within(&self, mut msg: Msg, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => return true,
                Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                    msg = back;
                    std::thread::sleep(Duration::from_micros(200));
                }
                Err(_) => return false,
            }
        }
    }

    /// Writes what is queued, syncs, and stops the writer.
    pub fn close(&self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(j) = lock(&self.join).take() {
            let _ = j.join();
        }
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.close();
    }
}

struct Writer {
    dir: PathBuf,
    shared: Arc<Shared>,
    seq: u64,
    open: Option<(String, File)>,
    /// The date of the last file chosen, kept while the file is closed after an error.
    date: String,
    buf: Vec<u8>,
    buf_lines: u64,
    dirty: bool,
    last_sync: Instant,
    last_maintain: Instant,
}

impl Writer {
    fn new(dir: PathBuf, shared: Arc<Shared>) -> Self {
        Self {
            dir,
            shared,
            seq: 0,
            open: None,
            date: String::new(),
            buf: Vec::new(),
            buf_lines: 0,
            dirty: false,
            last_sync: Instant::now(),
            last_maintain: Instant::now(),
        }
    }

    fn path(&self, date: &str) -> PathBuf {
        self.dir.join(file_name(date))
    }

    /// Starts writing the file of `date` and runs the retention for the closed ones.
    fn roll(&mut self, date: &str) -> io::Result<()> {
        self.commit();
        self.sync();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(date))?;
        self.open = Some((date.to_owned(), file));
        date.clone_into(&mut self.date);
        self.maintain();
        Ok(())
    }

    fn maintain(&mut self) {
        self.last_maintain = Instant::now();
        if self.shared.maintaining.swap(true, Ordering::SeqCst) {
            return;
        }
        let (dir, shared) = (self.dir.clone(), self.shared.clone());
        let active = self.path(&self.date);
        let spawned = std::thread::Builder::new()
            .name("tandem-journal-maintenance".into())
            .spawn({
                let (dir, shared) = (dir, shared.clone());
                move || {
                    let policy = *lock(&shared.policy);
                    let r = retention::maintain(
                        &dir,
                        &JOURNAL,
                        Some(&active),
                        &policy,
                        SystemTime::now(),
                    );
                    shared.maintaining.store(false, Ordering::SeqCst);
                    match r {
                        Ok(rep) if rep.compressed + rep.deleted > 0 => tracing::info!(
                            "journal retention: {} files compressed, {} deleted ({} bytes freed)",
                            rep.compressed,
                            rep.deleted,
                            rep.freed
                        ),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("journal retention failed: {e}"),
                    }
                }
            });
        if spawned.is_err() {
            shared.maintaining.store(false, Ordering::SeqCst);
        }
    }

    fn run(&mut self, rx: &Receiver<Msg>) {
        let mut acks: Vec<SyncSender<()>> = Vec::new();
        'outer: loop {
            let first = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let mut stop = false;
            let mut force_sync = false;
            let ident = {
                let i = lock(&self.shared.ident);
                (i.machine.clone(), i.os.clone())
            };
            let mut n = 0;
            let mut next = first;
            while let Some(msg) = next.take() {
                match msg {
                    Msg::Rec(p) => {
                        self.gap_if_any(&ident);
                        force_sync |= !is_periodic(&p.event);
                        self.append(&ident, p, &mut acks);
                    }
                    Msg::Flush(ack) => {
                        force_sync = true;
                        acks.push(ack);
                    }
                    Msg::Stop => {
                        stop = true;
                        break;
                    }
                }
                n += 1;
                if n >= BATCH {
                    break;
                }
                next = rx.try_recv().ok();
            }
            self.gap_if_any(&ident);
            self.commit();
            if force_sync || (self.dirty && self.last_sync.elapsed() >= SYNC_EVERY) {
                self.sync();
            }
            for a in acks.drain(..) {
                let _ = a.try_send(());
            }
            if self.last_maintain.elapsed() >= MAINTAIN_EVERY {
                self.maintain();
            }
            if stop {
                break 'outer;
            }
        }
        // Everything already queued when the senders went away or `Stop` arrived.
        let ident = {
            let i = lock(&self.shared.ident);
            (i.machine.clone(), i.os.clone())
        };
        let mut acks = Vec::new();
        while let Ok(Msg::Rec(p)) = rx.try_recv() {
            self.append(&ident, p, &mut acks);
        }
        self.commit();
        self.sync();
        for a in acks {
            let _ = a.try_send(());
        }
    }

    /// Reports records lost since the last report, before the next one is written.
    fn gap_if_any(&mut self, ident: &(String, String)) {
        let lost = self.shared.dropped.swap(0, Ordering::SeqCst);
        if lost > 0 {
            let p = Pending {
                ts_ms: clock::now_ms(),
                mono_ns: 0,
                event: "journal_gap".into(),
                fields: json!({"lost": lost, "cause": "queue_full"}),
                ack: None,
            };
            self.append(ident, p, &mut Vec::new());
        }
    }

    fn append(&mut self, ident: &(String, String), p: Pending, acks: &mut Vec<SyncSender<()>>) {
        let date = clock::date(p.ts_ms);
        // Only forward: a record stamped just before midnight that arrives after one
        // stamped just after stays in the new day's file.
        if date > self.date
            && let Err(e) = self.roll(&date)
        {
            tracing::warn!("journal: could not open the file of {date}: {e}");
            self.open = None;
            date.clone_into(&mut self.date);
        }
        self.seq += 1;
        let line = json!({
            "ts": clock::rfc3339(p.ts_ms),
            "mono_ns": p.mono_ns,
            "seq": self.seq,
            "boot": self.shared.boot,
            "machine": ident.0,
            "os": ident.1,
            "version": self.shared.version,
            "event": p.event,
            "f": p.fields,
        });
        // A `Value` always serializes.
        if let Ok(s) = serde_json::to_string(&line) {
            self.buf.extend_from_slice(s.as_bytes());
            self.buf.push(b'\n');
            self.buf_lines += 1;
        }
        if p.event != "journal_gap" {
            self.shared.written.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(a) = p.ack {
            acks.push(a);
        }
        if self.buf.len() > STUCK_BUFFER {
            // The disk has refused writes for a long time: bounded memory beats the lines.
            let lost = std::mem::take(&mut self.buf_lines);
            self.buf.clear();
            self.shared.dropped.fetch_add(lost, Ordering::SeqCst);
            self.shared.lost_total.fetch_add(lost, Ordering::SeqCst);
        }
    }

    /// Hands the buffered lines to the file. On an error the lines stay for the next try.
    fn commit(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        if self.open.is_none() {
            let date = self.date.clone();
            match OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.path(&date))
            {
                Ok(f) => self.open = Some((date, f)),
                Err(_) => return,
            }
        }
        if let Some((_, f)) = &mut self.open {
            match f.write_all(&self.buf) {
                Ok(()) => {
                    self.buf.clear();
                    self.buf_lines = 0;
                    self.dirty = true;
                }
                Err(_) => self.open = None,
            }
        }
    }

    fn sync(&mut self) {
        if let Some((_, f)) = &self.open {
            let _ = f.sync_data();
        }
        self.dirty = false;
        self.last_sync = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use super::*;

    fn lines(dir: &Path) -> Vec<Value> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        names.sort();
        names
            .iter()
            .flat_map(|p| {
                BufReader::new(File::open(p).unwrap())
                    .lines()
                    .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
                    .collect::<Vec<Value>>()
            })
            .collect()
    }

    fn cfg(dir: &Path) -> Config {
        Config::new(dir, "A", "linux", "1.2.3")
    }

    #[test]
    fn a_record_carries_every_field_and_seq_counts_up() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(cfg(dir.path())).unwrap();
        j.record("agent.start", json!({"pid": 7}));
        j.record("focus.changed", json!({"epoch": 3, "cause": "edge"}));
        j.flush();
        let v = lines(dir.path());
        assert_eq!(v.len(), 2);
        assert_eq!(v[0]["event"], "agent.start");
        assert_eq!(v[0]["f"]["pid"], 7);
        assert_eq!(v[0]["machine"], "A");
        assert_eq!(v[0]["version"], "1.2.3");
        assert_eq!(v[0]["boot"], j.boot());
        assert_eq!(v[0]["seq"], 1);
        assert_eq!(v[1]["seq"], 2);
        assert!(v[0]["ts"].as_str().unwrap().ends_with('Z'));
        assert!(v[1]["mono_ns"].as_u64().unwrap() >= v[0]["mono_ns"].as_u64().unwrap());
    }

    #[test]
    fn a_durable_record_survives_a_crash_without_close() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(cfg(dir.path())).unwrap();
        j.record("input.session.start", json!({}));
        j.record_durable("agent.panic", json!({"message": "boom"}));
        // The process dies here: no flush, no close, no drop.
        std::mem::forget(j);
        let v = lines(dir.path());
        assert_eq!(
            v.iter()
                .map(|r| r["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["input.session.start", "agent.panic"]
        );
    }

    #[test]
    fn dropping_the_journal_writes_everything_queued() {
        let dir = tempfile::tempdir().unwrap();
        {
            let j = Journal::open(cfg(dir.path())).unwrap();
            for i in 0..500 {
                j.record("e", json!({"i": i}));
            }
        }
        assert_eq!(lines(dir.path()).len(), 500);
    }

    #[test]
    fn an_overflowing_queue_is_counted_and_reported_as_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cfg(dir.path());
        c.queue = 2;
        c.wait = Duration::ZERO;
        let j = Journal::open(c).unwrap();
        let sent = 2000u64;
        for i in 0..sent {
            j.record("e", json!({"i": i}));
        }
        j.flush();
        let v = lines(dir.path());
        let gap_total: u64 = v
            .iter()
            .filter(|r| r["event"] == "journal_gap")
            .map(|r| r["f"]["lost"].as_u64().unwrap())
            .sum();
        let events = v.iter().filter(|r| r["event"] == "e").count() as u64;
        assert!(gap_total > 0, "a queue of 2 must overflow");
        assert_eq!(gap_total, j.lost() - unreported(&j));
        assert_eq!(events + gap_total + unreported(&j), sent);
        // Seq stays contiguous: gaps are explicit records, not holes.
        for (i, r) in v.iter().enumerate() {
            assert_eq!(r["seq"], i as u64 + 1);
        }
    }

    /// Lost records after the last gap record (the writer reports on its next record).
    fn unreported(j: &Journal) -> u64 {
        j.shared.dropped.load(Ordering::SeqCst)
    }

    #[test]
    fn a_new_day_starts_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(cfg(dir.path())).unwrap();
        // Stamped by the producer: the writer decides the file from the record's own time.
        let tomorrow = clock::now_ms() + 86_400_000;
        let (ack, wait) = mpsc::sync_channel(1);
        assert!(j.send_within(
            Msg::Rec(Pending {
                ts_ms: tomorrow,
                mono_ns: 1,
                event: "agent.start".into(),
                fields: json!({}),
                ack: Some(ack),
            }),
            Duration::from_secs(1)
        ));
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(dir.path().join(file_name(&clock::date(tomorrow))).exists());
        // Today's file is closed now: retention may already have compressed it.
        let today = dir.path().join(file_name(&clock::date(clock::now_ms())));
        let gz = today.with_extension("jsonl.gz");
        assert!(today.exists() || gz.exists());
    }

    #[test]
    fn periodic_events_do_not_force_a_sync() {
        assert!(is_periodic("latency.summary"));
        assert!(!is_periodic("focus.changed"));
    }

    #[test]
    fn identity_can_change_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(cfg(dir.path())).unwrap();
        j.set_identity("B", "windows");
        j.record("x", json!({}));
        j.flush();
        let v = lines(dir.path());
        assert_eq!(
            (v[0]["machine"].as_str(), v[0]["os"].as_str()),
            (Some("B"), Some("windows"))
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(12))]

        /// Whatever the number of producers and records, with the default reserve nothing
        /// is lost: every record is in the file exactly once, in a contiguous sequence.
        #[test]
        fn a_burst_from_many_threads_loses_nothing(threads in 1usize..6, per in 1usize..1500) {
            let dir = tempfile::tempdir().unwrap();
            let j = Arc::new(Journal::open(cfg(dir.path())).unwrap());
            let hs: Vec<_> = (0..threads).map(|t| {
                let j = j.clone();
                std::thread::spawn(move || {
                    for i in 0..per {
                        j.record("burst", json!({"t": t, "i": i}));
                    }
                })
            }).collect();
            for h in hs { h.join().unwrap(); }
            j.flush();
            let v = lines(dir.path());
            proptest::prop_assert_eq!(j.lost(), 0);
            proptest::prop_assert_eq!(v.len(), threads * per);
            for (i, r) in v.iter().enumerate() {
                proptest::prop_assert_eq!(r["seq"].as_u64(), Some(i as u64 + 1));
            }
            // Per producer, its own order is kept.
            for t in 0..threads {
                let mine: Vec<u64> = v.iter().filter(|r| r["f"]["t"] == t).map(|r| r["f"]["i"].as_u64().unwrap()).collect();
                proptest::prop_assert_eq!(mine, (0..per as u64).collect::<Vec<_>>());
            }
        }
    }
}
