//! The placement pipe (T-370, [`crate::secure::placement`]): the helper's thread on the
//! `Default` desktop that places windows, and the agent's connector. Same DACL, first-instance
//! and LocalSystem checks as the input pipe ([`super::pipe`]); on top of them the helper serves
//! only `tandemd.exe` of its own session, and for at most
//! [`CLIENT_LIMIT`](crate::secure::placement::CLIENT_LIMIT).

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::ManuallyDrop;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tandem_input::windows::rescue::Win32WindowMover;
use windows::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::Pipes::{DisconnectNamedPipe, GetNamedPipeClientProcessId};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, OpenThread, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, THREAD_TERMINATE,
};
use windows::core::PWSTR;

use super::desktop::attach_default;
use super::pipe::{Descriptor, HELPER_SDDL, create_pipe, server_is_system, wait_client};
use super::{Owned, current_session, win_err};
use crate::secure::placement::{
    FramedPlacement, PlacementConnector, PlacementLink, PlacementServer, client_is_agent,
    client_overdue, placement_pipe_name,
};

/// Starts the helper's placement thread; a failure only costs the elevated windows' rescue.
pub fn spawn_placement(session: u32) {
    let started = std::thread::Builder::new()
        .name("tandem-placement".into())
        .spawn(move || {
            if let Err(e) = run_placement(session) {
                tracing::warn!(error = %e, "window placement unavailable");
            }
        });
    if let Err(e) = started {
        tracing::warn!(error = %e, "could not start the window placement");
    }
}

/// The client process of the pipe: its image and its session.
fn client_of(pipe: &Owned) -> io::Result<(String, u32)> {
    let mut pid = 0u32;
    // SAFETY: live server end of the pipe with a client connected; `pid` is an out pointer.
    unsafe { GetNamedPipeClientProcessId(pipe.0, &mut pid) }.map_err(win_err)?;
    let mut session = 0u32;
    // SAFETY: `session` is a valid out pointer.
    unsafe { ProcessIdToSessionId(pid, &mut session) }.map_err(win_err)?;
    // SAFETY: a query-only handle, owned below.
    let process = Owned(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(win_err)?,
    );
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` UTF-16 units and the call updates `len` with what it wrote.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .map_err(win_err)?;
    Ok((String::from_utf16_lossy(&buf[..len as usize]), session))
}

/// This thread, as a handle another thread can cancel its blocking pipe reads with.
fn this_thread() -> io::Result<Owned> {
    // SAFETY: no pointers; the handle is owned by the returned value.
    unsafe { OpenThread(THREAD_TERMINATE, false, GetCurrentThreadId()) }
        .map(Owned)
        .map_err(win_err)
}

/// Cuts a client that stays longer than
/// [`CLIENT_LIMIT`](crate::secure::placement::CLIENT_LIMIT): its blocking read is cancelled, so a
/// process that connects and says nothing cannot keep the pipe from the agent.
fn watchdog(thread: Owned, since: Arc<Mutex<Option<Instant>>>) {
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let started = *since.lock().unwrap_or_else(PoisonError::into_inner);
        if started.is_some_and(|s| client_overdue(s, Instant::now())) {
            // SAFETY: a live handle with THREAD_TERMINATE access to the serving thread; only
            // its pending synchronous I/O is cancelled.
            let _ = unsafe { CancelSynchronousIo(thread.0) };
        }
    }
}

fn run_placement(session: u32) -> io::Result<()> {
    // Before anything else on this thread: SetThreadDesktop needs a thread without windows.
    attach_default()?;
    let name = placement_pipe_name(session);
    let sd = Descriptor::from_sddl(HELPER_SDDL)?;
    let pipe = create_pipe(&name, &sd)?;
    let since = Arc::new(Mutex::new(None));
    {
        let thread = this_thread()?;
        let since = since.clone();
        std::thread::Builder::new()
            .name("tandem-placement-watchdog".into())
            .spawn(move || watchdog(thread, since))?;
    }
    tracing::info!(session, pipe = %name, "window placement serving");
    let server = PlacementServer::new(Win32WindowMover);
    loop {
        if let Err(e) = wait_client(&pipe) {
            tracing::warn!(error = %e, "waiting for the agent failed");
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        match client_of(&pipe) {
            Ok((image, s)) if s == session && client_is_agent(&image) => {
                *since.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
                // SAFETY: the File borrows the pipe handle for this client only: ManuallyDrop
                // keeps it from closing it, so the same instance serves the next client.
                let file = ManuallyDrop::new(unsafe { File::from_raw_handle(pipe.0.0) });
                let mut stream: &File = &file;
                if let Err(e) = server.serve(&mut stream) {
                    tracing::debug!(error = %e, "placement client ended");
                }
                *since.lock().unwrap_or_else(PoisonError::into_inner) = None;
            }
            Ok((image, s)) => {
                tracing::warn!(%image, session = s, "placement refused to a client that is not the agent");
            }
            Err(e) => tracing::warn!(error = %e, "placement: unknown client"),
        }
        // SAFETY: live pipe handle; it drops the client so the next one can connect.
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
    }
}

/// Opens this session's placement pipe from the agent.
#[derive(Debug, Default)]
pub struct PlacementPipe {
    session: Option<u32>,
}

impl PlacementPipe {
    pub fn new() -> Self {
        PlacementPipe {
            session: current_session().ok(),
        }
    }
}

impl PlacementConnector for PlacementPipe {
    fn connect(&mut self) -> Result<Box<dyn PlacementLink>, String> {
        let session = self.session.ok_or("the session is not known")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0)
            .open(placement_pipe_name(session))
            .map_err(|e| format!("the helper's placement pipe: {e}"))?;
        if !server_is_system(&file).map_err(|e| e.to_string())? {
            return Err("the placement pipe's process is not LocalSystem".into());
        }
        Ok(Box::new(FramedPlacement(file)))
    }
}
