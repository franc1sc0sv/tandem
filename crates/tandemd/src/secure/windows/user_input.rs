//! The helper's user input pipe on Windows (T-372, [`crate::secure::user_input`]): a thread
//! attached for good to the `Default` desktop serves `tandem-secure-user-<session>`, open to the
//! session's user at medium integrity like the hidden-screens pipe of T-370. The agent's side
//! is [`UserPipeConnector`].

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::ManuallyDrop;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED,
};
use windows::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
use windows::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};

use super::Owned;
use super::current_session;
use super::desktop::{WinDesktops, attach_default};
use super::pipe::{Descriptor, create_pipe, server_is_system};
use super::rescue::{client_session, session_user_sid, this_thread};
use crate::secure::desktop::Desktops;
use crate::secure::rescue::{ClientClock, hidden_pipe_sddl};
use crate::secure::routed::{ConnectError, FramedLink, HelperConnector, HelperLink};
use crate::secure::user_input::{UserInputServer, client_limit, user_pipe_name};

/// Starts the user input pipe; a failure only costs elevated windows to an unelevated agent.
pub fn spawn_user_input(session: u32) {
    let started = std::thread::Builder::new()
        .name("tandem-user-input".into())
        .spawn(move || {
            if let Err(e) = serve(session) {
                tracing::warn!(error = %e, "the user input pipe is unavailable");
            }
        });
    if let Err(e) = started {
        tracing::warn!(error = %e, "could not start the user input pipe");
    }
}

fn serve(session: u32) -> io::Result<()> {
    // First thing on this thread: its `SendInput` can then never reach `Winlogon` or the
    // screen saver, whatever a client asks.
    attach_default()?;
    let sink = tandem_input::windows::emulate::SendInputSink::new()
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut desktops = WinDesktops::default();
    let mut server = UserInputServer::new(sink, Box::new(move || desktops.input_name()));
    let sid = crate::secure::retry_until_ok(
        "the session user for the user input pipe",
        || session_user_sid(session),
        std::thread::sleep,
    );
    let sd = Descriptor::from_sddl(&hidden_pipe_sddl(&sid))?;
    let name = user_pipe_name(session);
    let pipe = create_pipe(&name, &sd)?;
    // The client has the hello limit to greet and then the idle limit between requests: a
    // process that greets and sits on the only instance is dropped (review of #241).
    let clock = Arc::new(ClientClock::default());
    let greeted = Arc::new(AtomicBool::new(false));
    {
        let thread = this_thread()?;
        let (clock, greeted) = (clock.clone(), greeted.clone());
        std::thread::Builder::new()
            .name("tandem-user-input-watchdog".into())
            .spawn(move || idle_watchdog(thread, &clock, &greeted))?;
    }
    tracing::info!(session, pipe = %name, "user input pipe serving");
    loop {
        // SAFETY: live pipe handle, synchronous call (no OVERLAPPED).
        if let Err(e) = unsafe { ConnectNamedPipe(pipe.0, None) } {
            let code = e.code();
            if code == ERROR_PIPE_CONNECTED.to_hresult() {
                // The client connected between CreateNamedPipe and ConnectNamedPipe.
            } else if code == ERROR_OPERATION_ABORTED.to_hresult() {
                // A late cancel of the watchdog: wait again at once.
                continue;
            } else {
                tracing::warn!(error = %e, "waiting for the agent failed");
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        }
        match client_session(&pipe) {
            Ok(s) if s == session => {
                greeted.store(false, Ordering::Relaxed);
                clock.start(Instant::now());
                // SAFETY: the File borrows the pipe handle for this client only: ManuallyDrop
                // keeps it from closing it, so the same instance serves the next client.
                let file = ManuallyDrop::new(unsafe { File::from_raw_handle(pipe.0.0) });
                let mut stream: &File = &file;
                let mut activity = |said_hello: bool| {
                    greeted.store(said_hello, Ordering::Relaxed);
                    clock.touch(Instant::now());
                };
                match server.serve(&mut stream, &mut activity) {
                    Ok(()) => tracing::info!("user input client disconnected"),
                    Err(e) => tracing::info!(error = %e, "user input client ended"),
                }
                clock.end();
            }
            Ok(s) => tracing::warn!(session = s, "user input refused from another session"),
            Err(e) => tracing::warn!(error = %e, "user input: unknown client"),
        }
        // SAFETY: live pipe handle; it drops the client so the next one can connect.
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
    }
}

/// Cuts the client silent past its limit ([`client_limit`]): its blocking read is cancelled.
/// Only the client it saw overdue is cut ([`ClientClock`]).
fn idle_watchdog(thread: Owned, clock: &ClientClock, greeted: &AtomicBool) {
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let limit = client_limit(greeted.load(Ordering::Relaxed));
        if let Some(generation) = clock.overdue_after(Instant::now(), limit) {
            clock.cancel_if(generation, || {
                // SAFETY: a live handle with THREAD_TERMINATE access to the serving thread;
                // only its pending synchronous I/O is cancelled.
                let _ = unsafe { windows::Win32::System::IO::CancelSynchronousIo(thread.0) };
            });
        }
    }
}

/// Opens this session's user input pipe from the agent.
#[derive(Debug, Default)]
pub struct UserPipeConnector {
    session: Option<u32>,
}

impl UserPipeConnector {
    pub fn new() -> Self {
        UserPipeConnector {
            session: current_session().ok(),
        }
    }
}

impl HelperConnector for UserPipeConnector {
    fn connect(&mut self) -> Result<Box<dyn HelperLink>, ConnectError> {
        let session = self.session.ok_or(ConnectError::NotRunning)?;
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0)
            .open(user_pipe_name(session));
        let file = match opened {
            Ok(f) => f,
            Err(e) => {
                return Err(match e.raw_os_error().map(|c| c as u32) {
                    Some(c) if c == ERROR_FILE_NOT_FOUND.0 || c == ERROR_PIPE_BUSY.0 => {
                        ConnectError::NotRunning
                    }
                    Some(c) if c == ERROR_ACCESS_DENIED.0 => ConnectError::NoAccess,
                    _ => ConnectError::Io(e),
                });
            }
        };
        // A pipe created first by someone else is not the helper's: it would see every key.
        if !server_is_system(&file)? {
            return Err(ConnectError::Untrusted(
                "its process is not LocalSystem".into(),
            ));
        }
        Ok(Box::new(FramedLink(file)))
    }
}
