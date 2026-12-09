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

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

pub const ENV_VAR: &str = "TANDEM_LOG";
const FILE: &str = "tandemd.log";

/// Returns the log file's path.
pub fn init(log_dir: &Path) -> io::Result<PathBuf> {
    crate::paths::create_private_dir(log_dir)?;
    let path = log_dir.join(FILE);
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    let filter = EnvFilter::try_from_env(ENV_VAR).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(NonBlocking::spawn("stdout", io::stdout())?))
        .with(
            fmt::layer()
                .with_ansi(false)
                .with_writer(NonBlocking::spawn("file", file)?),
        )
        .try_init()
        .map_err(io::Error::other)?;
    Ok(path)
}

/// Also writes panics to the log (T-334): the default hook only prints to stderr, which the
/// LaunchAgent and the Windows scheduled task do not keep.
pub fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        flush();
        previous(info);
    }));
}

/// Lines waiting to be written, per writer. A burst bigger than this is dropped and counted.
const QUEUE: usize = 4096;
/// How long [`flush`] waits for each writer.
const FLUSH_WAIT: Duration = Duration::from_secs(1);

enum Msg {
    Line(Vec<u8>),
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

/// A `tracing` writer that hands each line to a thread of its own (see the module).
#[derive(Clone)]
pub struct NonBlocking {
    tx: SyncSender<Msg>,
    dropped: Arc<AtomicU64>,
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
        let dropped = Arc::new(AtomicU64::new(0));
        std::thread::Builder::new()
            .name(format!("tandem-log-{name}"))
            .spawn({
                let dropped = dropped.clone();
                move || write_all(rx, out, &dropped)
            })?;
        Ok(Self { tx, dropped })
    }
}

fn write_all(rx: Receiver<Msg>, mut out: impl Write, dropped: &AtomicU64) {
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Line(line) => {
                let _ = out.write_all(&line);
            }
            Msg::Flush(done) => {
                let _ = out.flush();
                let _ = done.try_send(());
                continue;
            }
        }
        // After the line it was behind: the gap is between that line and the next one.
        let lost = dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            let _ = writeln!(
                out,
                "(the log fell behind: {lost} lines were dropped here so that no thread waited for it)"
            );
        }
    }
}

/// One event's text; it is queued whole when the formatter drops it.
pub struct Line<'a> {
    buf: Vec<u8>,
    to: &'a NonBlocking,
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
        if let Err(TrySendError::Full(_)) = self.to.tx.try_send(Msg::Line(line)) {
            self.to.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl<'a> MakeWriter<'a> for NonBlocking {
    type Writer = Line<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Line {
            buf: Vec::new(),
            to: self,
        }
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
