//! `tracing` to stdout and to `<data>/logs/tandemd.log`.
//!
//! The level comes from `TANDEM_LOG` (`EnvFilter` syntax, for example `tandemd=debug`);
//! by default, `info`.
//!
//! Writing never blocks the thread that logs (T-367): each line goes to a bounded queue
//! and a thread of its own writes it. A slow disk, an antivirus holding the file or a
//! console whose output is paused would otherwise stop every thread that logs, the
//! runtimes and the input threads included, all at once. If the queue is full the line is
//! dropped and counted, and the writer says how many were lost. [`flush`] waits (bounded)
//! for what is queued, before the process exits.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tracing::{Level, Metadata};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

pub const ENV_VAR: &str = "TANDEM_LOG";
/// Forces the copy on stdout even when it is not a terminal.
pub const STDOUT_VAR: &str = "TANDEM_LOG_STDOUT";

/// Returns the log file's path.
///
/// The file rolls by day and size and its closed files are compressed and trimmed
/// ([`crate::logfile`], T-376). stdout only gets a copy when it is a terminal: under launchd
/// it is a file, and the copy made it grow for ever next to the real log.
pub fn init(log_dir: &Path) -> io::Result<PathBuf> {
    use std::io::IsTerminal;

    crate::paths::create_private_dir(log_dir)?;
    let file = crate::logfile::RollingFile::open(log_dir)?;
    let filter = EnvFilter::try_from_env(ENV_VAR).unwrap_or_else(|_| EnvFilter::new("info"));
    let stdout = if io::stdout().is_terminal() || std::env::var_os(STDOUT_VAR).is_some() {
        Some(fmt::layer().with_writer(NonBlocking::spawn("stdout", io::stdout())?))
    } else {
        None
    };
    tracing_subscriber::registry()
        .with(filter)
        .with(stdout)
        .with(
            fmt::layer()
                .with_ansi(false)
                .with_writer(NonBlocking::spawn("file", file)?),
        )
        .try_init()
        .map_err(io::Error::other)?;
    Ok(log_dir.join(crate::logfile::FILE))
}

/// What the logs may keep, from `[logs]` in `tandem.toml`: it applies from the next
/// retention pass (a day change or a restart) for the text log, and from the next hourly
/// one for the journal.
pub fn set_retention(cfg: &crate::config::LogsConfig) {
    *crate::logfile::policy()
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = cfg.text_policy();
    if let Some(j) = tandem_journal::global() {
        j.set_policy(cfg.journal_policy());
    }
}

/// Opens the audit journal in `<log_dir>/journal` and records the agent's start (T-376).
pub fn init_journal(
    log_dir: &Path,
    machine: &str,
    os: &str,
    cfg: &crate::config::LogsConfig,
) -> io::Result<()> {
    let mut c = tandem_journal::Config::new(
        log_dir.join("journal"),
        machine,
        os,
        env!("CARGO_PKG_VERSION"),
    );
    c.policy = cfg.journal_policy();
    let j = tandem_journal::init(c)?;
    j.record_durable(
        "agent.start",
        tandem_journal::json!({
            "pid": std::process::id(),
            "exe": std::env::current_exe().ok().map(|p| p.display().to_string()),
        }),
    );
    Ok(())
}

/// macOS: what the old `~/Library/Logs/Tandem/tandemd.log` (launchd's output file) holds
/// moves into the log directory, where retention takes care of it
/// ([`crate::logfile::migrate_legacy`]).
pub fn migrate_launchd_log(log_dir: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let Some(home) = dirs::home_dir() else { return };
    let legacy = home.join("Library/Logs/Tandem/tandemd.log");
    match crate::logfile::migrate_legacy(&legacy, log_dir) {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            "the old launchd log ({n} bytes) moved into {}",
            log_dir.display()
        ),
        Err(e) => tracing::warn!("could not move the old launchd log: {e}"),
    }
}

/// Also writes panics to the log (T-334): the default hook only prints to stderr, which the
/// LaunchAgent and the Windows scheduled task do not keep. The journal gets it durably
/// (T-376): the record is synced before the process goes on to die.
pub fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        tandem_journal::record_durable(
            "agent.panic",
            tandem_journal::json!({
                "message": info.to_string(),
                "thread": std::thread::current().name().map(str::to_owned),
            }),
        );
        flush();
        previous(info);
    }));
}

/// Lines waiting to be written, per writer. A burst of `INFO` and below bigger than this is
/// dropped and counted.
const QUEUE: usize = 4096;
/// `WARN` and `ERROR` lines kept aside while the queue is full. They are what explains a
/// problem, so they are never dropped for a burst: only past this many (a sink stuck
/// for good) are they counted as dropped too, so memory stays bounded.
const RESERVED: usize = 65_536;
/// How long [`flush`] waits for each writer.
const FLUSH_WAIT: Duration = Duration::from_secs(1);

enum Msg {
    /// A line and whether it is `WARN` or `ERROR`.
    Line(Vec<u8>, bool),
    /// Something was put aside in the reserve: the writer looks at it.
    Wake,
    Flush(SyncSender<()>),
}

/// The writers' queues, for [`flush`].
fn queues() -> &'static Mutex<Vec<SyncSender<Msg>>> {
    static QUEUES: OnceLock<Mutex<Vec<SyncSender<Msg>>>> = OnceLock::new();
    QUEUES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Waits, at most a second per writer, for the queued lines to be written.
pub fn flush() {
    let queues = queues()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for q in queues {
        flush_one(&q);
    }
}

fn flush_one(q: &SyncSender<Msg>) {
    let (done, wait) = mpsc::sync_channel(1);
    let deadline = Instant::now() + FLUSH_WAIT;
    // The queue may be full: it is retried until the deadline.
    let mut msg = Msg::Flush(done);
    loop {
        match q.try_send(msg) {
            Ok(()) => {
                let _ = wait.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                return;
            }
            Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                msg = back;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    }
}

/// What the writer thread shares with the threads that log.
#[derive(Default)]
struct Shared {
    dropped: AtomicU64,
    /// `WARN` and `ERROR` lines that found the queue full.
    reserved: Mutex<VecDeque<Vec<u8>>>,
    /// `WARN` and `ERROR` lines in the queue. They are older than anything in the reserve,
    /// so the reserve waits for them: an `ERROR` never overtakes the `WARN` before it.
    queued_important: AtomicUsize,
}

impl Shared {
    fn reserved(&self) -> MutexGuard<'_, VecDeque<Vec<u8>>> {
        self.reserved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A `tracing` writer that hands each line to a thread of its own (see the module).
#[derive(Clone)]
pub struct NonBlocking {
    tx: SyncSender<Msg>,
    shared: Arc<Shared>,
}

impl NonBlocking {
    /// Starts the thread that writes to `out`.
    pub fn spawn<W: Write + Send + 'static>(name: &str, out: W) -> io::Result<Self> {
        let w = Self::with_queue(name, out, QUEUE)?;
        queues()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(w.tx.clone());
        Ok(w)
    }

    fn with_queue<W: Write + Send + 'static>(name: &str, out: W, size: usize) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(size);
        let shared = Arc::new(Shared::default());
        std::thread::Builder::new()
            .name(format!("tandem-log-{name}"))
            .spawn({
                let shared = shared.clone();
                move || write_all(rx, out, &shared)
            })?;
        Ok(Self { tx, shared })
    }

    fn line(&self, important: bool) -> Line<'_> {
        Line {
            buf: Vec::new(),
            to: self,
            important,
        }
    }
}

fn write_all(rx: Receiver<Msg>, mut out: impl Write, shared: &Shared) {
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Line(line, important) => {
                let _ = out.write_all(&line);
                if important {
                    shared.queued_important.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Msg::Wake => {}
            Msg::Flush(done) => {
                drain(&mut out, shared);
                let _ = out.flush();
                let _ = done.try_send(());
                continue;
            }
        }
        drain(&mut out, shared);
    }
}

/// Writes what was put aside and says how many lines were lost. Both go after the line the
/// writer was behind on: the gap is between that line and the next one.
fn drain(out: &mut impl Write, shared: &Shared) {
    let reserved: Vec<Vec<u8>> = {
        let mut reserved = shared.reserved();
        if shared.queued_important.load(Ordering::SeqCst) > 0 {
            Vec::new()
        } else {
            reserved.drain(..).collect()
        }
    };
    for line in reserved {
        let _ = out.write_all(&line);
    }
    let lost = shared.dropped.swap(0, Ordering::Relaxed);
    if lost > 0 {
        let _ = writeln!(
            out,
            "(the log fell behind: {lost} lines were dropped here so that no thread waited for it)"
        );
    }
}

/// One event's text; it is queued whole when the formatter drops it.
pub struct Line<'a> {
    buf: Vec<u8>,
    to: &'a NonBlocking,
    /// `WARN` or `ERROR`: never dropped for a full queue.
    important: bool,
}

impl Write for Line<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Line<'_> {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.buf);
        let shared = &self.to.shared;
        if !self.important {
            if let Err(TrySendError::Full(_)) = self.to.tx.try_send(Msg::Line(line, false)) {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        {
            // Under the reserve's lock: while something waits in the reserve, a newer
            // important line goes behind it instead of into the queue, so the order holds.
            let mut reserved = shared.reserved();
            let line = if reserved.is_empty() {
                shared.queued_important.fetch_add(1, Ordering::SeqCst);
                match self.to.tx.try_send(Msg::Line(line, true)) {
                    Ok(()) => return,
                    Err(TrySendError::Full(Msg::Line(line, _))) => {
                        shared.queued_important.fetch_sub(1, Ordering::SeqCst);
                        line
                    }
                    Err(_) => {
                        shared.queued_important.fetch_sub(1, Ordering::SeqCst);
                        return;
                    }
                }
            } else {
                line
            };
            if reserved.len() >= RESERVED {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            reserved.push_back(line);
        }
        // If the writer emptied the queue meanwhile it waits on it: this wakes it. If the
        // queue is still full, the writer drains the reserve after its next line anyway.
        let _ = self.to.tx.try_send(Msg::Wake);
    }
}

impl<'a> MakeWriter<'a> for NonBlocking {
    type Writer = Line<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        self.line(false)
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        self.line(matches!(*meta.level(), Level::WARN | Level::ERROR))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar;

    use super::*;

    /// A sink that blocks every write until it is opened, like a console whose output
    /// is paused or a file an antivirus holds.
    #[derive(Clone, Default)]
    struct Gate {
        open: Arc<(Mutex<bool>, Condvar)>,
        out: Arc<Mutex<Vec<u8>>>,
        /// The writer reached the sink (and is holding a line there).
        entered: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Gate {
        fn open(&self) {
            *self.open.0.lock().unwrap() = true;
            self.open.1.notify_all();
        }

        fn text(&self) -> String {
            String::from_utf8(self.out.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Gate {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.entered.store(true, Ordering::SeqCst);
            let (lock, cv) = &*self.open;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            self.out.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn log(w: &NonBlocking, text: &str) {
        let mut line = w.make_writer();
        line.write_all(text.as_bytes()).unwrap();
    }

    /// Like a `WARN` or `ERROR` event (what `make_writer_for` gives them).
    fn warn(w: &NonBlocking, text: &str) {
        let mut line = w.line(true);
        line.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_warning_behind_a_full_queue_is_written_when_the_sink_opens() {
        let gate = Gate::default();
        let w = NonBlocking::with_queue("test", gate.clone(), 8).unwrap();
        for i in 0..100 {
            log(&w, &format!("info {i}\n"));
        }
        let started = Instant::now();
        warn(&w, "WARN the link went down\n");
        warn(&w, "ERROR and stayed down\n");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "it must not wait"
        );
        gate.open();
        flush_one(&w.tx);
        let text = gate.text();
        assert!(text.contains("WARN the link went down\n"), "{text}");
        assert!(text.contains("ERROR and stayed down\n"), "{text}");
        // The INFO burst was what got dropped, and it is said.
        assert!(text.contains("lines were dropped"), "{text}");
        let warn_at = text.find("WARN").unwrap();
        let error_at = text.find("ERROR").unwrap();
        assert!(warn_at < error_at, "{text}");
    }

    #[test]
    fn an_error_in_the_reserve_does_not_overtake_a_warning_in_the_queue() {
        let gate = Gate::default();
        let w = NonBlocking::with_queue("test", gate.clone(), 2).unwrap();
        log(&w, "info 0\n");
        // The writer holds "info 0" in the closed sink: the queue is empty again.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gate.entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        warn(&w, "WARN first\n");
        log(&w, "info 1\n");
        // The queue is full: this one goes to the reserve.
        warn(&w, "ERROR second\n");
        gate.open();
        flush_one(&w.tx);
        let text = gate.text();
        let warn_at = text.find("WARN first").unwrap();
        let error_at = text.find("ERROR second").unwrap();
        assert!(warn_at < error_at, "{text}");
    }

    #[test]
    fn the_dropped_count_is_written_on_flush_too() {
        let gate = Gate::default();
        let w = NonBlocking::with_queue("test", gate.clone(), 2).unwrap();
        for i in 0..20 {
            log(&w, &format!("info {i}\n"));
        }
        gate.open();
        // No later line: only the flush can say it.
        flush_one(&w.tx);
        let text = gate.text();
        assert!(text.contains("lines were dropped"), "{text}");
    }

    #[test]
    fn warn_and_error_events_get_the_reserved_path() {
        use tracing_subscriber::fmt::MakeWriter as _;
        let gate = Gate::default();
        let w = NonBlocking::with_queue("test", gate, 2).unwrap();
        let meta = |level| {
            tracing::Metadata::new(
                "e",
                "t",
                level,
                None,
                None,
                None,
                tracing::field::FieldSet::new(&[], tracing::callsite::Identifier(&CALLSITE)),
                tracing::metadata::Kind::EVENT,
            )
        };
        assert!(w.make_writer_for(&meta(Level::WARN)).important);
        assert!(w.make_writer_for(&meta(Level::ERROR)).important);
        assert!(!w.make_writer_for(&meta(Level::INFO)).important);
        assert!(!w.make_writer_for(&meta(Level::DEBUG)).important);
    }

    struct Callsite;
    static CALLSITE: Callsite = Callsite;
    impl tracing::callsite::Callsite for Callsite {
        fn set_interest(&self, _: tracing::subscriber::Interest) {}
        fn metadata(&self) -> &tracing::Metadata<'_> {
            unimplemented!()
        }
    }

    #[test]
    fn a_blocked_sink_never_blocks_the_thread_that_logs() {
        let gate = Gate::default();
        let w = NonBlocking::with_queue("test", gate.clone(), 8).unwrap();
        let started = Instant::now();
        for i in 0..1000 {
            log(&w, &format!("line {i}\n"));
        }
        assert!(started.elapsed() < Duration::from_millis(200));
        gate.open();
        // A later line, once the writer catches up, says how many were lost.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gate.text().contains("lines were dropped") && Instant::now() < deadline {
            log(&w, "after\n");
            std::thread::sleep(Duration::from_millis(20));
        }
        let text = gate.text();
        assert!(text.starts_with("line 0\n"), "{text}");
        assert!(text.contains("lines were dropped"), "{text}");
    }

    #[test]
    fn lines_keep_their_order_and_flush_waits_for_them() {
        let gate = Gate::default();
        gate.open();
        let w = NonBlocking::with_queue("test", gate.clone(), QUEUE).unwrap();
        for i in 0..100 {
            log(&w, &format!("line {i}\n"));
        }
        flush_one(&w.tx);
        let want: String = (0..100).map(|i| format!("line {i}\n")).collect();
        assert_eq!(gate.text(), want);
    }
}
