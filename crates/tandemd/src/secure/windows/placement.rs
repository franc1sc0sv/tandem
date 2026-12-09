//! The placement pipe (T-370, [`crate::secure::placement`]): the helper's thread on the
//! `Default` desktop that places windows, and the agent's connector. Same DACL, first-instance
//! and LocalSystem checks as the input pipe ([`super::pipe`]).

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::ManuallyDrop;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::time::Duration;

use tandem_input::windows::rescue::Win32WindowMover;
use windows::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
use windows::Win32::System::Pipes::DisconnectNamedPipe;

use super::current_session;
use super::desktop::attach_default;
use super::pipe::{Descriptor, HELPER_SDDL, create_pipe, server_is_system, wait_client};
use crate::secure::placement::{
    FramedPlacement, PlacementConnector, PlacementLink, PlacementServer, placement_pipe_name,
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

fn run_placement(session: u32) -> io::Result<()> {
    // Before anything else on this thread: SetThreadDesktop needs a thread without windows.
    attach_default()?;
    let name = placement_pipe_name(session);
    let sd = Descriptor::from_sddl(HELPER_SDDL)?;
    let pipe = create_pipe(&name, &sd)?;
    tracing::info!(session, pipe = %name, "window placement serving");
    let server = PlacementServer::new(Win32WindowMover);
    loop {
        if let Err(e) = wait_client(&pipe) {
            tracing::warn!(error = %e, "waiting for the agent failed");
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        // SAFETY: the File borrows the pipe handle for this client only: ManuallyDrop keeps it
        // from closing it, so the same instance serves the next client.
        let file = ManuallyDrop::new(unsafe { File::from_raw_handle(pipe.0.0) });
        let mut stream: &File = &file;
        if let Err(e) = server.serve(&mut stream) {
            tracing::debug!(error = %e, "placement client ended");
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
