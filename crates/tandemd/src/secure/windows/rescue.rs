//! The helper's window rescue on Windows (T-370, [`crate::secure::rescue`]): a thread on the
//! `Default` desktop runs the rescue with the Win32 mover (on each hidden set, each window
//! event and every second), and another serves the hidden-screens pipe, open to the session's
//! user at medium integrity. The agent's side is [`HiddenPipe`].

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::ManuallyDrop;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tandem_input::windows::rescue::{Win32WindowMover, WindowWatch};
use windows::Win32::Foundation::{ERROR_OPERATION_ABORTED, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::Pipes::{DisconnectNamedPipe, GetNamedPipeClientProcessId};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};
use windows::core::PWSTR;

use super::desktop::attach_default;
use super::pipe::{Descriptor, create_pipe, server_is_system};
use super::{Owned, current_session, win_err};
use crate::secure::rescue::{
    ClientClock, FramedHidden, HelperRescue, HiddenConnector, HiddenLink, HiddenServer,
    hidden_pipe_name, hidden_pipe_sddl,
};

/// How long the rescue waits after a turn: an animation is a burst of window events.
const SETTLE: Duration = Duration::from_millis(150);
/// The sweep without any event.
const SWEEP: Duration = Duration::from_secs(1);

/// Starts the helper's rescue; a failure only costs the rescue of the elevated windows.
pub fn spawn_rescue(session: u32) {
    let started = std::thread::Builder::new()
        .name("tandem-rescue".into())
        .spawn(move || {
            if let Err(e) = run_rescue(session) {
                tracing::warn!(error = %e, "window rescue unavailable in the helper");
            }
        });
    if let Err(e) = started {
        tracing::warn!(error = %e, "could not start the helper's window rescue");
    }
}

fn run_rescue(session: u32) -> io::Result<()> {
    // Before anything else on this thread: SetThreadDesktop needs a thread without windows.
    attach_default()?;
    let rescue = Arc::new(HelperRescue::new(Arc::new(Win32WindowMover)));
    let (wake, woken) = mpsc::channel::<()>();
    // The window events, on a thread of their own (this process starts on `winsta0\default`).
    let _watch = {
        let wake = wake.clone();
        WindowWatch::start(Arc::new(move || {
            let _ = wake.send(());
        }))
        .map_err(|e| tracing::info!(error = %e, "window events unavailable in the helper"))
        .ok()
    };
    {
        let rescue = rescue.clone();
        std::thread::Builder::new()
            .name("tandem-hidden-pipe".into())
            .spawn(move || {
                let server = HiddenServer::new(Box::new(move |keys| {
                    rescue.set_hidden(keys, Instant::now());
                    let _ = wake.send(());
                }));
                if let Err(e) = serve_hidden(session, &server) {
                    tracing::warn!(error = %e, "the hidden-screens pipe is unavailable");
                }
            })?;
    }
    tracing::info!(session, "window rescue serving");
    loop {
        match woken.recv_timeout(SWEEP) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
        rescue.turn(Instant::now());
        std::thread::sleep(SETTLE);
        while woken.try_recv().is_ok() {}
    }
}

/// The SID of the user signed in to `session`, as a string.
pub(super) fn session_user_sid(session: u32) -> io::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is an out pointer; the handle is owned below. LocalSystem holds the
    // SeTcbPrivilege the call needs.
    unsafe { WTSQueryUserToken(session, &mut token) }.map_err(win_err)?;
    let token = Owned(token);
    let mut len = 0u32;
    // SAFETY: first call only learns the size; it fails on purpose with a null buffer.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` has `len` bytes, aligned to 8, enough for a TOKEN_USER.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut len,
        )
    }
    .map_err(win_err)?;
    // SAFETY: GetTokenInformation left a TOKEN_USER at the start of `buf`, still alive.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = PWSTR::null();
    // SAFETY: `sid` points into `buf`; `text` is allocated by the call and freed below.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(win_err)?;
    // SAFETY: a null-terminated string the call just wrote.
    let s = unsafe { text.to_string() }.map_err(|e| io::Error::other(e.to_string()));
    // SAFETY: allocated by ConvertSidToStringSidW with LocalAlloc.
    let _ = unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    s
}

/// This thread, as a handle another thread can cancel its blocking pipe reads with.
pub(super) fn this_thread() -> io::Result<Owned> {
    // SAFETY: no pointers; the handle is owned by the returned value.
    unsafe { OpenThread(THREAD_TERMINATE, false, GetCurrentThreadId()) }
        .map(Owned)
        .map_err(win_err)
}

/// Cuts a client that stays longer than the limit: its blocking read is cancelled, so a
/// process that connects and says nothing cannot keep the pipe from the agent. Only the client
/// it saw overdue is cut ([`ClientClock`]). It does not help with a thread stuck outside
/// synchronous I/O, which the pipe thread never is: it only reads, writes and stores the set.
fn watchdog(thread: Owned, clock: Arc<ClientClock>) {
    loop {
        std::thread::sleep(Duration::from_millis(250));
        if let Some(generation) = clock.overdue(Instant::now()) {
            clock.cancel_if(generation, || {
                // SAFETY: a live handle with THREAD_TERMINATE access to the serving thread;
                // only its pending synchronous I/O is cancelled.
                let _ = unsafe { CancelSynchronousIo(thread.0) };
            });
        }
    }
}

/// The client process's session.
pub(super) fn client_session(pipe: &Owned) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: live server end of the pipe with a client connected; `pid` is an out pointer.
    unsafe { GetNamedPipeClientProcessId(pipe.0, &mut pid) }.map_err(win_err)?;
    let mut session = 0u32;
    // SAFETY: `session` is a valid out pointer.
    unsafe { ProcessIdToSessionId(pid, &mut session) }.map_err(win_err)?;
    Ok(session)
}

fn serve_hidden(session: u32, server: &HiddenServer) -> io::Result<()> {
    let sid = crate::secure::retry_until_ok(
        "the session user for the hidden-screens pipe",
        || session_user_sid(session),
        std::thread::sleep,
    );
    let sd = Descriptor::from_sddl(&hidden_pipe_sddl(&sid))?;
    let name = hidden_pipe_name(session);
    let pipe = create_pipe(&name, &sd)?;
    let clock = Arc::new(ClientClock::default());
    {
        let thread = this_thread()?;
        let clock = clock.clone();
        std::thread::Builder::new()
            .name("tandem-hidden-watchdog".into())
            .spawn(move || watchdog(thread, clock))?;
    }
    tracing::info!(session, pipe = %name, "hidden-screens pipe serving");
    loop {
        // SAFETY: live pipe handle, synchronous call (no OVERLAPPED).
        if let Err(e) = unsafe { windows::Win32::System::Pipes::ConnectNamedPipe(pipe.0, None) } {
            let code = e.code();
            if code == windows::Win32::Foundation::ERROR_PIPE_CONNECTED.to_hresult() {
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
        // The set moves nothing by itself, so who sends it matters little: the DACL already
        // limits it to the session's user, and here it must also come from this session.
        match client_session(&pipe) {
            Ok(s) if s == session => {
                clock.start(Instant::now());
                // SAFETY: the File borrows the pipe handle for this client only: ManuallyDrop
                // keeps it from closing it, so the same instance serves the next client.
                let file = ManuallyDrop::new(unsafe { File::from_raw_handle(pipe.0.0) });
                let mut stream: &File = &file;
                if let Err(e) = server.serve(&mut stream) {
                    tracing::debug!(error = %e, "hidden-screens client ended");
                }
                clock.end();
            }
            Ok(s) => tracing::warn!(session = s, "hidden screens refused from another session"),
            Err(e) => tracing::warn!(error = %e, "hidden screens: unknown client"),
        }
        // SAFETY: live pipe handle; it drops the client so the next one can connect.
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
    }
}

/// Opens this session's hidden-screens pipe from the agent.
#[derive(Debug, Default)]
pub struct HiddenPipe {
    session: Option<u32>,
}

impl HiddenPipe {
    pub fn new() -> Self {
        HiddenPipe {
            session: current_session().ok(),
        }
    }
}

impl HiddenConnector for HiddenPipe {
    fn connect(&mut self) -> Result<Box<dyn HiddenLink>, String> {
        let session = self.session.ok_or("the session is not known")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0)
            .open(hidden_pipe_name(session))
            .map_err(|e| format!("the helper's hidden-screens pipe: {e}"))?;
        // A pipe created first by someone else is not the helper's.
        if !server_is_system(&file).map_err(|e| e.to_string())? {
            return Err("the hidden-screens pipe's process is not LocalSystem".into());
        }
        Ok(Box::new(FramedHidden(file)))
    }
}
