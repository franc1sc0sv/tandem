//! One UI per user (T-368).
//!
//! The UI can be started from several places: the Dock, Finder, the Start menu, the agent
//! launching it beside itself ([`tandemd::ui_open`]) or the updater. On macOS LaunchServices
//! only stops a second launch of the bundle, not a direct `exec` of `tandem-ui`; on Windows
//! nothing stops it. A second UI meant a second tray icon and two windows.
//!
//! The first UI takes an exclusive lock on a file of the data directory and listens on a
//! loopback port it writes beside it. A later one finds the lock taken, asks the first to show
//! its main window through that port and exits. The OS releases the lock on any exit, so a
//! crashed UI leaves nothing stale behind; a port file left over only makes a later forward fail.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// File locked by the running UI.
pub const LOCK_FILE: &str = "ui.lock";
/// File with the loopback port the running UI listens on.
pub const PORT_FILE: &str = "ui.port";

/// What a second UI sends.
const SHOW: &str = "show";
/// How long a second UI waits for the first one to publish its port (it may still be starting).
const PORT_WAIT: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_millis(100);
/// Limit to a stray connection that sends nothing.
const READ_TIMEOUT: Duration = Duration::from_secs(1);

/// Which UI this process is.
#[derive(Debug)]
pub enum Instance {
    /// No other UI runs: this one goes on and serves [`Primary::serve`].
    First(Primary),
    /// Another UI runs: it was asked to show its window (or why it could not be), and this
    /// one must exit without opening anything.
    Second(io::Result<()>),
}

/// The running UI's lock and listener.
#[derive(Debug)]
pub struct Primary {
    lock: File,
    listener: TcpListener,
}

#[derive(Debug, thiserror::Error)]
#[error("could not check for another Tandem UI in {}: {source}", dir.display())]
pub struct ClaimError {
    dir: PathBuf,
    #[source]
    source: io::Error,
}

/// Takes the UI's place in `dir` (which must exist) or, if another UI holds it, forwards the
/// launch to it.
pub fn claim(dir: &Path) -> Result<Instance, ClaimError> {
    let err = |source| ClaimError {
        dir: dir.to_owned(),
        source,
    };
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .map_err(err)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(Instance::Second(forward(dir))),
        Err(TryLockError::Error(e)) => return Err(err(e)),
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(err)?;
    let port = listener.local_addr().map_err(err)?.port();
    // Written whole and renamed: a second UI never reads half a number.
    let tmp = dir.join(format!("{PORT_FILE}.tmp"));
    fs::write(&tmp, port.to_string()).map_err(err)?;
    fs::rename(&tmp, dir.join(PORT_FILE)).map_err(err)?;
    Ok(Instance::First(Primary { lock, listener }))
}

impl Primary {
    /// Calls `on_show` for each later launch, on a thread of its own. `on_show` must not block
    /// for long. The returned [`Place`] holds the lock: keep it for the life of the UI.
    pub fn serve(self, on_show: impl Fn() + Send + 'static) -> io::Result<Place> {
        let Primary { lock, listener } = self;
        std::thread::Builder::new()
            .name("ui-instance".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    match conn {
                        Ok(conn) if asked_to_show(&conn) => on_show(),
                        Ok(_) => {}
                        Err(e) => eprintln!("tandem-ui: a second launch could not connect: {e}"),
                    }
                }
            })?;
        Ok(Place {
            lock: Mutex::new(Some(lock)),
        })
    }
}

/// The running UI's hold on its place.
#[derive(Debug)]
pub struct Place {
    lock: Mutex<Option<File>>,
}

impl Place {
    /// Lets a new UI take the place while this one is still running: a restart (the update on
    /// macOS) launches the new UI before the old one exits, and it must not just forward to it.
    pub fn release(&self) {
        let mut lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        drop(lock.take());
    }
}

fn asked_to_show(conn: &TcpStream) -> bool {
    if conn.set_read_timeout(Some(READ_TIMEOUT)).is_err() {
        return false;
    }
    let mut line = String::new();
    // A line longer than this is not ours.
    let mut reader = BufReader::new(io::Read::take(conn, 64));
    reader.read_line(&mut line).is_ok() && line.trim() == SHOW
}

/// Asks the UI holding the lock to show its window.
fn forward(dir: &Path) -> io::Result<()> {
    let deadline = Instant::now() + PORT_WAIT;
    loop {
        match try_forward(dir) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(RETRY),
        }
    }
}

fn try_forward(dir: &Path) -> io::Result<()> {
    let text = fs::read_to_string(dir.join(PORT_FILE))?;
    let port: u16 = text
        .trim()
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{PORT_FILE}: {e}")))?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut conn = TcpStream::connect_timeout(&addr, READ_TIMEOUT)?;
    conn.write_all(format!("{SHOW}\n").as_bytes())?;
    conn.flush()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn first(dir: &Path) -> Primary {
        match claim(dir).unwrap() {
            Instance::First(p) => p,
            Instance::Second(r) => panic!("expected the first UI, got a second one: {r:?}"),
        }
    }

    #[test]
    fn a_second_launch_shows_the_first_window_and_does_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let (shown, show_seen) = mpsc::channel();
        let _place = first(dir.path())
            .serve(move || shown.send(()).unwrap())
            .unwrap();

        match claim(dir.path()).unwrap() {
            Instance::Second(r) => r.unwrap(),
            Instance::First(_) => panic!("two UIs at once"),
        }
        show_seen.recv_timeout(Duration::from_secs(5)).unwrap();

        // And again: the first keeps serving.
        assert!(matches!(
            claim(dir.path()).unwrap(),
            Instance::Second(Ok(()))
        ));
        show_seen.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn the_place_is_free_again_once_the_first_ends() {
        let dir = tempfile::tempdir().unwrap();
        let ui = first(dir.path());
        drop(ui);
        let _again = first(dir.path());
    }

    #[test]
    fn a_restart_takes_the_place_of_the_ui_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let (shown, show_seen) = mpsc::channel();
        let old = first(dir.path())
            .serve(move || shown.send(()).unwrap())
            .unwrap();
        old.release();
        // The new UI starts while the old one has not exited yet.
        let new = first(dir.path());
        assert!(show_seen.recv_timeout(Duration::from_millis(300)).is_err());
        drop(new);
    }

    #[test]
    fn without_a_reachable_first_the_second_still_does_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let ui = first(dir.path());
        // The first one's port no longer answers (e.g. a port file from a crashed UI).
        let dead = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        fs::write(dir.path().join(PORT_FILE), port.to_string()).unwrap();
        match claim(dir.path()).unwrap() {
            Instance::Second(r) => assert!(r.is_err()),
            Instance::First(_) => panic!("two UIs at once"),
        }
        drop(ui);
    }

    #[test]
    fn only_a_show_line_shows() {
        let dir = tempfile::tempdir().unwrap();
        let (shown, show_seen) = mpsc::channel();
        let _place = first(dir.path())
            .serve(move || shown.send(()).unwrap())
            .unwrap();
        let port: u16 = fs::read_to_string(dir.path().join(PORT_FILE))
            .unwrap()
            .parse()
            .unwrap();
        let mut stray = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stray.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        drop(stray);
        assert!(show_seen.recv_timeout(Duration::from_millis(300)).is_err());
    }
}
