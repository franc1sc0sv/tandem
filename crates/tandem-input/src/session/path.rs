//! The paths of a session (T-366): the session belongs to the two machines, not to a
//! connection. Whoever manages the links (the agent) hands the driver each new path —
//! a connection with the session's stream already open — whatever caused it: the active
//! link changed, or the same link came back with another connection. The driver moves
//! to it without ending the session.

use std::future::Future;

use tandem_link::transport::{Connection, ControlStream};
use tokio::sync::mpsc;

/// A connection and the session's stream over it.
pub struct Path {
    pub conn: Connection,
    pub stream: ControlStream,
}

/// Where the next paths come from.
pub trait Paths: Send {
    /// The next path, or `None` if no more will come. It must be cancel-safe: the driver
    /// waits for it together with everything else.
    fn next_path(&mut self) -> impl Future<Output = Option<Path>> + Send;
}

impl Paths for mpsc::UnboundedReceiver<Path> {
    fn next_path(&mut self) -> impl Future<Output = Option<Path>> + Send {
        self.recv()
    }
}

impl Paths for mpsc::Receiver<Path> {
    fn next_path(&mut self) -> impl Future<Output = Option<Path>> + Send {
        self.recv()
    }
}

/// A session with a single path: none ever comes after the first.
pub struct NoPaths;

impl Paths for NoPaths {
    fn next_path(&mut self) -> impl Future<Output = Option<Path>> + Send {
        std::future::pending()
    }
}
