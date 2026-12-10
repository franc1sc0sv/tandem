//! The session agent's `SendInput`: through the helper when it is up, locally when not.
//!
//! [`RoutedSink`] is the [`InputSink`] the agent's emulator writes to on Windows. The
//! emulator keeps its state (cursor position, pressed keys, screens) and only the final
//! `INPUT` records cross to the helper, which injects them on whatever desktop has the input.
//! Going through the helper also on the normal desktop is deliberate: as SYSTEM it is not
//! stopped by UIPI over elevated windows, which the agent's own `SendInput` is.
//!
//! When the helper is missing (service not installed, stopped, another session, another
//! version) it injects locally as before and tries to reconnect every
//! [`RECONNECT_EVERY`], so a missing service costs nothing per event.
//!
//! Ctrl+Alt+Del cannot be injected: Windows ignores it unless it comes from `SendSAS`.
//! [`SasChord`] spots it in the records and the sink asks the helper for a secure attention
//! sequence instead of sending the Delete.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use tandem_input::windows::emulate::{
    Desktop, EmulateError, InputSink, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    WinInput,
};

use super::SecureStatus;
use super::protocol::{PROTOCOL_VERSION, Reply, Request, WireInput, read_frame, write_frame};
use super::uipi::{Episodes, ForegroundProbe, LogGate, Verdict};

/// Time between connection attempts while the helper is missing.
pub const RECONNECT_EVERY: Duration = Duration::from_secs(2);

/// Why the helper could not be reached.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("the service is not installed")]
    NotInstalled,
    #[error("the helper is not running in this session")]
    NotRunning,
    #[error("access to the helper denied (the agent is not elevated)")]
    NoAccess,
    /// The pipe exists but its server is not SYSTEM: someone else squats the name.
    #[error("the pipe's server is not the Tandem helper: {0}")]
    Untrusted(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl ConnectError {
    fn status(&self) -> SecureStatus {
        match self {
            ConnectError::NotInstalled => SecureStatus::NotInstalled,
            ConnectError::NoAccess => SecureStatus::NoAccess,
            ConnectError::NotRunning | ConnectError::Untrusted(_) | ConnectError::Io(_) => {
                SecureStatus::NotRunning
            }
        }
    }
}

/// What a link to the helper reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The elevated pipe: every desktop (UAC, sign-in) and Ctrl+Alt+Del.
    Full,
    /// The user pipe (T-372): elevated windows on the normal desktop only.
    DefaultDesktop,
}

/// One request and its reply.
pub trait HelperLink: Send {
    fn call(&mut self, request: &Request) -> io::Result<Reply>;

    fn scope(&self) -> Scope {
        Scope::Full
    }
}

/// A link to the user pipe ([`super::user_input`]).
pub struct UserLink(pub Box<dyn HelperLink>);

impl HelperLink for UserLink {
    fn call(&mut self, request: &Request) -> io::Result<Reply> {
        self.0.call(request)
    }

    fn scope(&self) -> Scope {
        Scope::DefaultDesktop
    }
}

/// The elevated pipe first; when it refuses this agent (not elevated), the user pipe of
/// T-372, so elevated windows keep getting the input.
pub struct FallbackConnector {
    elevated: Box<dyn HelperConnector>,
    user: Box<dyn HelperConnector>,
}

impl FallbackConnector {
    pub fn new(elevated: Box<dyn HelperConnector>, user: Box<dyn HelperConnector>) -> Self {
        FallbackConnector { elevated, user }
    }
}

impl HelperConnector for FallbackConnector {
    fn connect(&mut self) -> Result<Box<dyn HelperLink>, ConnectError> {
        match self.elevated.connect() {
            Err(ConnectError::NoAccess) => match self.user.connect() {
                Ok(link) => Ok(Box::new(UserLink(link))),
                Err(e) => {
                    // The helper is up (it refused us) but has no user pipe: a service from
                    // before T-372, or its pipe failed. The status stays "not elevated".
                    tracing::debug!(error = %e, "the helper's user input pipe is not reachable");
                    Err(ConnectError::NoAccess)
                }
            },
            other => other,
        }
    }
}

/// Opens links to this session's helper.
pub trait HelperConnector: Send {
    fn connect(&mut self) -> Result<Box<dyn HelperLink>, ConnectError>;
}

/// A [`HelperLink`] over any byte stream (the pipe on Windows, memory in the tests).
pub struct FramedLink<S: Read + Write + Send>(pub S);

impl<S: Read + Write + Send> HelperLink for FramedLink<S> {
    fn call(&mut self, request: &Request) -> io::Result<Reply> {
        write_frame(&mut self.0, request)?;
        read_frame(&mut self.0)?.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    }
}

const SC_CTRL: u16 = 0x1D;
const SC_ALT: u16 = 0x38;
/// Delete (`E0 53`) and the keypad's Del (`53`): both make the chord.
const SC_DELETE: u16 = 0x53;

/// Spots Ctrl+Alt+Delete in the records that go out.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SasChord {
    /// Left and right of each (`[left, right]`).
    ctrl: [bool; 2],
    alt: [bool; 2],
    /// The Delete whose press became a SAS: its release is dropped too.
    swallowed: Option<bool>,
}

/// What [`SasChord::split`] leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    pub inputs: Vec<WinInput>,
    pub sas: bool,
}

impl SasChord {
    /// Updates the modifiers with `inputs` and takes out the Delete that completes the
    /// chord (and its release). The rest goes out in the same order.
    pub fn split(&mut self, inputs: &[WinInput]) -> Split {
        let mut out = Vec::with_capacity(inputs.len());
        let mut sas = false;
        for input in inputs {
            let WinInput::Keyboard { scan, flags, .. } = *input else {
                out.push(*input);
                continue;
            };
            if flags & KEYEVENTF_SCANCODE == 0 {
                out.push(*input);
                continue;
            }
            let down = flags & KEYEVENTF_KEYUP == 0;
            let side = usize::from(flags & KEYEVENTF_EXTENDEDKEY != 0);
            match scan {
                SC_CTRL => self.ctrl[side] = down,
                SC_ALT => self.alt[side] = down,
                SC_DELETE => {
                    let extended = side == 1;
                    if down && self.ctrl.contains(&true) && self.alt.contains(&true) {
                        self.swallowed = Some(extended);
                        sas = true;
                        continue;
                    }
                    if !down && self.swallowed == Some(extended) {
                        self.swallowed = None;
                        continue;
                    }
                }
                _ => {}
            }
            out.push(*input);
        }
        Split { inputs: out, sas }
    }
}

pub struct RoutedSink<L: InputSink> {
    local: L,
    connector: Box<dyn HelperConnector>,
    link: Option<Box<dyn HelperLink>>,
    next_attempt: Option<Instant>,
    chord: SasChord,
    status: SecureStatus,
    /// UIPI failures without a helper (T-363): logged once per episode.
    episodes: Episodes,
    /// Which starts and ends of those episodes reach the log (T-372).
    log_gate: LogGate,
    /// Lines logged: (pauses, resumes).
    logged: (u64, u64),
    /// The user pipe refuses the batches: a protected desktop has the input.
    off_default: bool,
    foreground: Option<Box<dyn ForegroundProbe>>,
    /// Where status changes go: the process-wide value the module reads.
    report: fn(SecureStatus),
}

impl<L: InputSink> RoutedSink<L> {
    pub fn new(local: L, connector: Box<dyn HelperConnector>) -> Self {
        RoutedSink {
            local,
            connector,
            link: None,
            next_attempt: None,
            chord: SasChord::default(),
            status: SecureStatus::Unknown,
            episodes: Episodes::default(),
            log_gate: LogGate::default(),
            logged: (0, 0),
            off_default: false,
            foreground: None,
            report: super::report_status,
        }
    }

    /// With a way to tell who has the foreground: local failures caused by an elevated window
    /// become a quiet, published episode instead of one error per event.
    pub fn with_foreground(mut self, probe: Box<dyn ForegroundProbe>) -> Self {
        self.foreground = Some(probe);
        self
    }

    /// Events lost in the current UIPI episode.
    pub fn blocked_events(&self) -> u64 {
        self.episodes.count()
    }

    /// Pause and resume lines logged so far.
    pub fn logged_transitions(&self) -> (u64, u64) {
        self.logged
    }

    /// A local injection (`op`) failed with `error`. Outside an episode the helper is tried
    /// right away (a service installed a moment ago is used at once). `Ok(())`: the failure
    /// is UIPI and already accounted for; `Err`: report it.
    fn local_failed(
        &mut self,
        op: &str,
        error: EmulateError,
        now: Instant,
    ) -> Result<(), EmulateError> {
        let Some(probe) = self.foreground.as_deref() else {
            return Err(error);
        };
        match self.episodes.failure(now, probe) {
            Verdict::Other => Err(error),
            Verdict::Started { process } => {
                if let Some(unlogged) = self.log_gate.pause(now) {
                    self.logged.0 += 1;
                    tracing::warn!(
                        %process, %op, %error, status = ?self.status, unlogged,
                        "an elevated window has the foreground and the helper of the protected \
                         screens service is not reachable; injection is paused until it changes \
                         (counting the lost events; more pauses within 30 s are not logged)"
                    );
                }
                Ok(())
            }
            Verdict::Ongoing => Ok(()),
        }
    }

    fn recovered(&mut self, now: Instant) {
        if let Some((process, lost)) = self.episodes.recovered()
            && let Some(unlogged) = self.log_gate.resume(now)
        {
            self.logged.1 += 1;
            tracing::info!(%process, lost, unlogged, "injection works again");
        }
    }

    /// The first failure of an episode asks for the helper now, not at the next 2 s mark.
    fn retry_helper_now(&mut self, now: Instant) {
        // `ensure_link` already tried at this very instant: asking again gains nothing.
        let just_tried = self.next_attempt == Some(now + RECONNECT_EVERY);
        if !self.episodes.is_active() && !just_tried {
            self.next_attempt = None;
            self.ensure_link(now);
        }
    }

    /// With another destination for the status (tests: not the process-wide one).
    pub fn with_reporter(mut self, report: fn(SecureStatus)) -> Self {
        self.report = report;
        self
    }

    pub fn status(&self) -> SecureStatus {
        self.status
    }

    pub fn local(&self) -> &L {
        &self.local
    }

    fn set_status(&mut self, status: SecureStatus) {
        if self.status != status {
            self.status = status;
            (self.report)(status);
        }
    }

    /// The link to the helper, connecting if it is time to try.
    fn ensure_link(&mut self, now: Instant) {
        if self.link.is_some() || self.next_attempt.is_some_and(|t| now < t) {
            return;
        }
        self.next_attempt = Some(now + RECONNECT_EVERY);
        let mut link = match self.connector.connect() {
            Ok(link) => link,
            Err(e) => {
                tracing::debug!(error = %e, "secure desktop helper not reachable");
                self.set_status(e.status());
                return;
            }
        };
        match link.call(&Request::Hello {
            protocol: PROTOCOL_VERSION,
        }) {
            Ok(Reply::Ok) => {
                let status = match link.scope() {
                    Scope::Full => SecureStatus::Connected,
                    Scope::DefaultDesktop => SecureStatus::ElevatedWindowsOnly,
                };
                self.link = Some(link);
                self.set_status(status);
            }
            Ok(Reply::Version { protocol }) => {
                tracing::warn!(
                    helper = protocol,
                    agent = PROTOCOL_VERSION,
                    "the secure desktop service is from another version"
                );
                self.set_status(SecureStatus::Outdated);
            }
            Ok(other) => {
                tracing::warn!(?other, "unexpected reply to the helper hello");
                self.set_status(SecureStatus::NotRunning);
            }
            Err(e) => {
                tracing::debug!(error = %e, "helper hello failed");
                self.set_status(SecureStatus::NotRunning);
            }
        }
    }

    /// Sends `request` to the helper. `None` if there is no link or it broke (then it is
    /// dropped and a reconnection is due). A broken link is reopened once right away: the user
    /// pipe drops a link that stayed idle (T-372), and the event that finds it must not be
    /// lost or go out locally into UIPI.
    fn call(&mut self, request: &Request) -> Option<Reply> {
        let link = self.link.as_mut()?;
        match link.call(request) {
            Ok(reply) => Some(reply),
            Err(e) => {
                tracing::debug!(error = %e, "the helper link broke; opening it again");
                self.link = None;
                self.next_attempt = None;
                self.ensure_link(Instant::now());
                if let Some(link) = self.link.as_mut()
                    && let Ok(reply) = link.call(request)
                {
                    return Some(reply);
                }
                tracing::info!(error = %e, "lost the secure desktop helper; injecting locally");
                self.link = None;
                self.next_attempt = None;
                self.set_status(SecureStatus::NotRunning);
                None
            }
        }
    }

    /// [`InputSink::send`] at the instant `now`.
    pub fn send_at(&mut self, inputs: &[WinInput], now: Instant) -> Result<(), EmulateError> {
        self.ensure_link(now);
        let full = self.link.as_ref().is_some_and(|l| l.scope() == Scope::Full);
        let split = if full {
            self.chord.split(inputs)
        } else {
            // Without the elevated helper there is nobody to send the SAS: the keys go out as
            // they are, but the modifiers are still followed for when it comes back.
            self.chord.split(inputs);
            Split {
                inputs: inputs.to_vec(),
                sas: false,
            }
        };
        let mut result = Ok(());
        if !split.inputs.is_empty() {
            let wire = split.inputs.iter().map(WireInput::from).collect();
            // `send_local` ends the UIPI episode itself: an `Ok` from it can also be a failure
            // already counted in the episode.
            result = match self.call(&Request::Inject(wire)) {
                Some(reply) => self.helper_result(reply, split.inputs.len(), now),
                None => self.send_local(&split.inputs, now),
            };
        }
        if split.sas {
            match self.call(&Request::Sas) {
                Some(Reply::Ok) => tracing::info!("Ctrl+Alt+Del sent"),
                Some(other) => tracing::warn!(?other, "the helper refused Ctrl+Alt+Del"),
                None => tracing::warn!("Ctrl+Alt+Del lost: the helper went away"),
            }
        }
        result
    }
}

impl<L: InputSink> RoutedSink<L> {
    /// The batch without a helper; on failure, the UIPI accounting and an immediate retry
    /// through a helper that may have appeared.
    fn send_local(&mut self, inputs: &[WinInput], now: Instant) -> Result<(), EmulateError> {
        let Err(error) = self.local.send(inputs) else {
            self.recovered(now);
            return Ok(());
        };
        self.retry_helper_now(now);
        if self.link.is_some() {
            let wire = inputs.iter().map(WireInput::from).collect();
            if let Some(reply) = self.call(&Request::Inject(wire)) {
                return self.helper_result(reply, inputs.len(), now);
            }
        }
        self.local_failed("SendInput", error, now)
    }
}

impl<L: InputSink> RoutedSink<L> {
    /// What the helper answered to a batch. Through the user pipe, a batch refused because
    /// another desktop has the input (a UAC prompt, the lock screen) is a quiet pause like the
    /// UIPI ones: those desktops need the elevated agent, and an error per event would bury
    /// the log.
    fn helper_result(
        &mut self,
        reply: Reply,
        expected: usize,
        now: Instant,
    ) -> Result<(), EmulateError> {
        let user = self
            .link
            .as_ref()
            .is_some_and(|l| l.scope() == Scope::DefaultDesktop);
        if user && let Reply::Blocked { sent: 0, .. } = reply {
            if !self.off_default {
                self.off_default = true;
                if let Some(unlogged) = self.log_gate.pause(now) {
                    self.logged.0 += 1;
                    tracing::warn!(
                        unlogged,
                        "the input is on a protected screen (UAC prompt, lock screen), which \
                         needs the agent elevated; its events are dropped until it closes"
                    );
                }
            }
            return Ok(());
        }
        let r = reply_to_result(reply, expected);
        if r.is_ok() {
            if self.off_default {
                self.off_default = false;
                if let Some(unlogged) = self.log_gate.resume(now) {
                    self.logged.1 += 1;
                    tracing::info!(unlogged, "the input is back on the normal desktop");
                }
            }
            self.recovered(now);
        }
        r
    }
}

fn reply_to_result(reply: Reply, expected: usize) -> Result<(), EmulateError> {
    match reply {
        Reply::Ok => Ok(()),
        Reply::Blocked { sent, expected } => Err(EmulateError::Blocked {
            sent: sent as usize,
            expected: expected as usize,
        }),
        Reply::Failed(message) => Err(EmulateError::Os {
            op: "helper SendInput",
            code: 0,
            message,
        }),
        Reply::Version { .. } => Err(EmulateError::Blocked { sent: 0, expected }),
    }
}

impl<L: InputSink> InputSink for RoutedSink<L> {
    fn send(&mut self, inputs: &[WinInput]) -> Result<(), EmulateError> {
        self.send_at(inputs, Instant::now())
    }

    fn desktop(&self) -> Result<Desktop, EmulateError> {
        self.local.desktop()
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        self.local.cursor_pos()
    }

    /// Only without the helper: with it, the input may be on another desktop (UAC, the
    /// sign-in screen), where this process cannot move the cursor; there it goes as input.
    fn set_cursor_pos(&mut self, x: i32, y: i32) -> Result<bool, EmulateError> {
        self.ensure_link(Instant::now());
        if self.link.is_some() {
            return Ok(false);
        }
        let now = Instant::now();
        match self.local.set_cursor_pos(x, y) {
            Ok(moved) => {
                self.recovered(now);
                Ok(moved)
            }
            Err(error) => {
                self.retry_helper_now(now);
                if self.link.is_some() {
                    return Ok(false);
                }
                self.local_failed("SetCursorPos", error, now)
                    .map(|()| false)
            }
        }
    }

    // The cursor is drawn by the session's desktop, whoever injects: MouseKeys is a
    // system setting, set from here.
    fn cursor_hidden(&self) -> bool {
        self.local.cursor_hidden()
    }

    fn force_cursor(&mut self, on: bool) -> Result<(), EmulateError> {
        self.local.force_cursor(on)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};

    use tandem_input::windows::TANDEM_EXTRA_INFO;

    use super::*;

    fn one_screen() -> Desktop {
        let r = tandem_input::Rect::new(0, 0, 1920, 1080);
        Desktop {
            virtual_rect: r,
            monitors: vec![r],
        }
    }

    /// What reached each side, shared with the test.
    #[derive(Debug, Default)]
    struct Seen {
        local: Vec<WinInput>,
        forced: Vec<bool>,
        helper: Vec<Request>,
        connects: usize,
        /// The local sink fails like `SetCursorPos` under UIPI.
        fail_local: bool,
        /// The open link breaks at its next request (the helper dropped it as idle).
        drop_link: bool,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Up,
        Missing,
        Denied,
        OtherVersion,
        /// Accepts the hello and then breaks.
        Breaks,
    }

    struct Fake {
        seen: Arc<Mutex<Seen>>,
        mode: Arc<Mutex<Mode>>,
    }

    struct FakeLink {
        seen: Arc<Mutex<Seen>>,
        mode: Arc<Mutex<Mode>>,
    }

    impl HelperLink for FakeLink {
        fn call(&mut self, request: &Request) -> io::Result<Reply> {
            let mode = *self.mode.lock().unwrap();
            if let Request::Hello { .. } = request {
                return Ok(match mode {
                    Mode::OtherVersion => Reply::Version { protocol: 99 },
                    _ => Reply::Ok,
                });
            }
            if mode == Mode::Breaks || std::mem::take(&mut self.seen.lock().unwrap().drop_link) {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            self.seen.lock().unwrap().helper.push(request.clone());
            Ok(Reply::Ok)
        }
    }

    impl HelperConnector for Fake {
        fn connect(&mut self) -> Result<Box<dyn HelperLink>, ConnectError> {
            self.seen.lock().unwrap().connects += 1;
            match *self.mode.lock().unwrap() {
                Mode::Missing => Err(ConnectError::NotRunning),
                Mode::Denied => Err(ConnectError::NoAccess),
                _ => Ok(Box::new(FakeLink {
                    seen: self.seen.clone(),
                    mode: self.mode.clone(),
                })),
            }
        }
    }

    struct Local(Arc<Mutex<Seen>>);

    impl InputSink for Local {
        fn send(&mut self, inputs: &[WinInput]) -> Result<(), EmulateError> {
            let mut seen = self.0.lock().unwrap();
            if seen.fail_local {
                return Err(uipi_error());
            }
            seen.local.extend_from_slice(inputs);
            Ok(())
        }
        fn desktop(&self) -> Result<Desktop, EmulateError> {
            Ok(one_screen())
        }
        fn cursor_pos(&self) -> Option<(i32, i32)> {
            Some((7, 8))
        }
        fn cursor_hidden(&self) -> bool {
            true
        }
        fn force_cursor(&mut self, on: bool) -> Result<(), EmulateError> {
            self.0.lock().unwrap().forced.push(on);
            Ok(())
        }
        fn set_cursor_pos(&mut self, _x: i32, _y: i32) -> Result<bool, EmulateError> {
            if self.0.lock().unwrap().fail_local {
                return Err(uipi_error());
            }
            Ok(true)
        }
    }

    fn uipi_error() -> EmulateError {
        EmulateError::Os {
            op: "SetCursorPos",
            code: 6,
            message: "The handle is invalid.".into(),
        }
    }

    fn uipi_sink(
        mode: Mode,
        name: &str,
    ) -> (RoutedSink<Local>, Arc<Mutex<Seen>>, Arc<Mutex<Mode>>) {
        let (s, seen, m) = sink(mode);
        seen.lock().unwrap().fail_local = true;
        let s = s.with_foreground(Box::new(crate::secure::uipi::tests::Fake::elevated(name)));
        (s, seen, m)
    }

    #[test]
    fn an_elevated_foreground_is_one_quiet_episode_not_an_error_per_event() {
        let _g = crate::secure::uipi::tests::GLOBAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let t = Instant::now();
        let (mut s, seen, _) = uipi_sink(Mode::Missing, "Taskmgr.exe");
        for i in 0..500 {
            s.send_at(&[mouse()], t + Duration::from_micros(i)).unwrap();
        }
        assert_eq!(s.blocked_events(), 500);
        assert_eq!(
            crate::secure::uipi::blocked().map(|b| b.process),
            Some("Taskmgr.exe".into())
        );
        // The helper is asked once at the start, not once per event.
        assert_eq!(seen.lock().unwrap().connects, 1);
        // Back to normal: the episode ends and the state clears.
        seen.lock().unwrap().fail_local = false;
        s.send_at(&[mouse()], t + Duration::from_secs(1)).unwrap();
        assert_eq!(s.blocked_events(), 0);
        assert_eq!(crate::secure::uipi::blocked(), None);
    }

    #[test]
    fn a_failure_with_no_elevated_foreground_is_still_an_error() {
        let _g = crate::secure::uipi::tests::GLOBAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut s, seen, _) = sink(Mode::Missing);
        seen.lock().unwrap().fail_local = true;
        // Without a probe, nothing is swallowed.
        assert!(s.send_at(&[mouse()], Instant::now()).is_err());
        let mut s = s.with_foreground(Box::new(crate::secure::uipi::tests::Fake(Mutex::new(None))));
        assert!(s.send_at(&[mouse()], Instant::now()).is_err());
        assert!(s.set_cursor_pos(1, 1).is_err());
    }

    #[test]
    fn a_freshly_installed_service_is_used_at_the_first_failure() {
        let _g = crate::secure::uipi::tests::GLOBAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let t = Instant::now();
        let (mut s, seen, mode) = uipi_sink(Mode::Missing, "Taskmgr.exe");
        // A recent failed attempt would normally hold the next one back for 2 s.
        s.send_at(&[mouse()], t).unwrap();
        *mode.lock().unwrap() = Mode::Up;
        // Another episode on another process would not retry, so end this one first.
        seen.lock().unwrap().fail_local = false;
        s.send_at(&[mouse()], t + Duration::from_millis(5)).unwrap();
        seen.lock().unwrap().fail_local = true;
        s.next_attempt = Some(t + RECONNECT_EVERY * 10);
        s.send_at(&[mouse()], t + Duration::from_millis(10))
            .unwrap();
        assert_eq!(
            injected(&seen.lock().unwrap()).len(),
            1,
            "went through the helper"
        );
        assert_eq!(s.status(), SecureStatus::Connected);
        assert_eq!(s.blocked_events(), 0);
    }

    #[test]
    fn the_cursor_move_under_uipi_is_also_quiet() {
        let _g = crate::secure::uipi::tests::GLOBAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut s, _, _) = uipi_sink(Mode::Missing, "Taskmgr.exe");
        for _ in 0..20 {
            assert!(!s.set_cursor_pos(3, 3).unwrap());
        }
        assert_eq!(s.blocked_events(), 20);
    }

    /// With the helper up the input may be on another desktop: the move goes through it.
    #[test]
    fn set_cursor_pos_only_without_the_helper() {
        let (mut s, _, mode) = sink(Mode::Missing);
        assert!(s.set_cursor_pos(5, 5).unwrap());
        *mode.lock().unwrap() = Mode::Up;
        s.next_attempt = None;
        assert!(!s.set_cursor_pos(5, 5).unwrap());
    }

    /// Without this, the wrapper swallowed the call and the PC's cursor stayed invisible.
    #[test]
    fn drawing_the_cursor_reaches_the_local_sink() {
        let (mut s, seen, _) = sink(Mode::Missing);
        assert!(s.cursor_hidden());
        s.force_cursor(true).unwrap();
        s.force_cursor(false).unwrap();
        assert_eq!(seen.lock().unwrap().forced, vec![true, false]);
    }

    fn sink(mode: Mode) -> (RoutedSink<Local>, Arc<Mutex<Seen>>, Arc<Mutex<Mode>>) {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let mode = Arc::new(Mutex::new(mode));
        let fake = Fake {
            seen: seen.clone(),
            mode: mode.clone(),
        };
        (
            RoutedSink::new(Local(seen.clone()), Box::new(fake)).with_reporter(|_| {}),
            seen,
            mode,
        )
    }

    fn key(scan: u16, extended: bool, down: bool) -> WinInput {
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        WinInput::Keyboard {
            vk: 0,
            scan,
            flags,
            extra_info: TANDEM_EXTRA_INFO,
        }
    }

    fn mouse() -> WinInput {
        WinInput::Mouse {
            dx: 1,
            dy: 2,
            data: 0,
            flags: 1,
            extra_info: TANDEM_EXTRA_INFO,
        }
    }

    fn injected(seen: &Seen) -> Vec<WinInput> {
        seen.helper
            .iter()
            .filter_map(|r| match r {
                Request::Inject(v) => Some(v.iter().map(WinInput::from).collect::<Vec<_>>()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn goes_through_the_helper_when_it_is_up() {
        let t = Instant::now();
        let (mut s, seen, _) = sink(Mode::Up);
        s.send_at(&[mouse()], t).unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.local.is_empty());
        assert_eq!(injected(&seen), [mouse()]);
        assert_eq!(s.status(), SecureStatus::Connected);
    }

    #[test]
    fn falls_back_to_local_and_retries_only_every_few_seconds() {
        let t = Instant::now();
        let (mut s, seen, mode) = sink(Mode::Missing);
        for i in 0..10 {
            s.send_at(&[mouse()], t + Duration::from_millis(i * 10))
                .unwrap();
        }
        assert_eq!(seen.lock().unwrap().local.len(), 10);
        assert_eq!(seen.lock().unwrap().connects, 1);
        assert_eq!(s.status(), SecureStatus::NotRunning);
        // The service comes up: the next attempt connects.
        *mode.lock().unwrap() = Mode::Up;
        s.send_at(&[mouse()], t + RECONNECT_EVERY).unwrap();
        assert_eq!(injected(&seen.lock().unwrap()).len(), 1);
        assert_eq!(s.status(), SecureStatus::Connected);
    }

    /// Review of #241: the user pipe drops a link that stays idle; the next event opens it
    /// again instead of going out locally (into UIPI, over an elevated window).
    #[test]
    fn a_link_dropped_as_idle_is_reopened_for_the_same_event() {
        let t = Instant::now();
        let (mut s, seen, _) = sink(Mode::Up);
        s.send_at(&[mouse()], t).unwrap();
        seen.lock().unwrap().drop_link = true;
        s.send_at(&[key(0x1E, false, true)], t + Duration::from_secs(60))
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.local.is_empty());
        assert_eq!(injected(&seen).len(), 2);
        assert_eq!(seen.connects, 2);
        assert_eq!(s.status(), SecureStatus::Connected);
    }

    #[test]
    fn a_broken_link_falls_back_without_losing_the_batch() {
        let t = Instant::now();
        let (mut s, seen, mode) = sink(Mode::Up);
        s.send_at(&[mouse()], t).unwrap();
        *mode.lock().unwrap() = Mode::Breaks;
        s.send_at(&[key(0x1E, false, true)], t).unwrap();
        assert_eq!(seen.lock().unwrap().local, [key(0x1E, false, true)]);
        assert_eq!(s.status(), SecureStatus::NotRunning);
    }

    #[test]
    fn an_unelevated_agent_or_another_version_reports_why() {
        let t = Instant::now();
        let (mut s, seen, _) = sink(Mode::Denied);
        s.send_at(&[mouse()], t).unwrap();
        assert_eq!(s.status(), SecureStatus::NoAccess);
        assert_eq!(seen.lock().unwrap().local.len(), 1);
        let (mut s, seen, _) = sink(Mode::OtherVersion);
        s.send_at(&[mouse()], t).unwrap();
        assert_eq!(s.status(), SecureStatus::Outdated);
        assert_eq!(seen.lock().unwrap().local.len(), 1, "it injects locally");
    }

    #[test]
    fn ctrl_alt_delete_becomes_a_sas_request() {
        let t = Instant::now();
        let (mut s, seen, _) = sink(Mode::Up);
        for i in [
            key(SC_CTRL, false, true),
            key(SC_ALT, false, true),
            key(SC_DELETE, true, true),
            key(SC_DELETE, true, false),
            key(SC_ALT, false, false),
            key(SC_CTRL, false, false),
        ] {
            s.send_at(&[i], t).unwrap();
        }
        let seen = seen.lock().unwrap();
        assert!(seen.helper.contains(&Request::Sas));
        let keys = injected(&seen);
        assert!(
            !keys.iter().any(|k| matches!(
                k,
                WinInput::Keyboard {
                    scan: SC_DELETE,
                    ..
                }
            )),
            "the Delete never reaches SendInput: {keys:?}"
        );
        assert_eq!(keys.len(), 4, "the modifiers go out and are released");
    }

    #[test]
    fn delete_alone_or_with_one_modifier_is_a_normal_key() {
        let mut chord = SasChord::default();
        let plain = [key(SC_DELETE, true, true), key(SC_DELETE, true, false)];
        assert_eq!(
            chord.split(&plain),
            Split {
                inputs: plain.to_vec(),
                sas: false
            }
        );
        let ctrl_only = [
            key(SC_CTRL, true, true),
            key(SC_DELETE, true, true),
            key(SC_DELETE, true, false),
            key(SC_CTRL, true, false),
        ];
        assert!(!chord.split(&ctrl_only).sas);
        // Right Ctrl + AltGr + keypad Del also counts.
        let split = chord.split(&[
            key(SC_CTRL, true, true),
            key(SC_ALT, true, true),
            key(SC_DELETE, false, true),
        ]);
        assert!(split.sas);
        assert_eq!(split.inputs.len(), 2);
    }

    #[test]
    fn without_a_helper_ctrl_alt_delete_goes_out_as_keys() {
        let t = Instant::now();
        let (mut s, seen, _) = sink(Mode::Missing);
        s.send_at(
            &[
                key(SC_CTRL, false, true),
                key(SC_ALT, false, true),
                key(SC_DELETE, true, true),
            ],
            t,
        )
        .unwrap();
        assert_eq!(seen.lock().unwrap().local.len(), 3);
    }

    #[test]
    fn screens_and_cursor_are_read_locally() {
        let (s, _, _) = sink(Mode::Up);
        assert_eq!(s.desktop().unwrap(), one_screen());
        assert_eq!(s.cursor_pos(), Some((7, 8)));
    }

    #[test]
    fn framed_link_talks_over_a_byte_stream() {
        // The "helper" answers Ok to whatever: the reply is already in the stream.
        struct Duplex {
            input: io::Cursor<Vec<u8>>,
            output: Vec<u8>,
        }
        impl Read for Duplex {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.input.read(buf)
            }
        }
        impl Write for Duplex {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.output.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut replies = Vec::new();
        write_frame(&mut replies, &Reply::Ok).unwrap();
        let mut link = FramedLink(Duplex {
            input: io::Cursor::new(replies),
            output: Vec::new(),
        });
        assert_eq!(link.call(&Request::Sas).unwrap(), Reply::Ok);
        let sent: Request = read_frame(&mut link.0.output.as_slice()).unwrap().unwrap();
        assert_eq!(sent, Request::Sas);
        // No more replies: the helper closed.
        assert!(link.call(&Request::Sas).is_err());
    }

    /// The helper's user pipe (T-372) on a thread of its own, with the real server: what
    /// reaches its `SendInput`, and which desktop has the input.
    struct UserPipe {
        injected: Arc<Mutex<Vec<WinInput>>>,
        desktop: Arc<Mutex<String>>,
        connects: Arc<Mutex<usize>>,
        requests: mpsc::Sender<(Request, mpsc::Sender<Reply>)>,
    }

    struct Recorder(Arc<Mutex<Vec<WinInput>>>);

    impl InputSink for Recorder {
        fn send(&mut self, inputs: &[WinInput]) -> Result<(), EmulateError> {
            self.0.lock().unwrap().extend_from_slice(inputs);
            Ok(())
        }
        fn desktop(&self) -> Result<Desktop, EmulateError> {
            Ok(one_screen())
        }
        fn cursor_pos(&self) -> Option<(i32, i32)> {
            None
        }
    }

    impl UserPipe {
        fn start() -> Self {
            let injected = Arc::new(Mutex::new(Vec::new()));
            let desktop = Arc::new(Mutex::new("Default".to_owned()));
            let (tx, rx) = mpsc::channel::<(Request, mpsc::Sender<Reply>)>();
            let (inj, desk) = (injected.clone(), desktop.clone());
            std::thread::spawn(move || {
                let mut server = crate::secure::user_input::UserInputServer::new(
                    Recorder(inj),
                    Box::new(move || Ok(desk.lock().unwrap().clone())),
                );
                while let Ok((req, reply)) = rx.recv() {
                    let _ = reply.send(server.handle(req, Instant::now()));
                }
            });
            UserPipe {
                injected,
                desktop,
                connects: Arc::new(Mutex::new(0)),
                requests: tx,
            }
        }

        fn connector(&self) -> Box<dyn HelperConnector> {
            Box::new(UserConnector {
                requests: self.requests.clone(),
                connects: self.connects.clone(),
            })
        }
    }

    struct UserConnector {
        requests: mpsc::Sender<(Request, mpsc::Sender<Reply>)>,
        connects: Arc<Mutex<usize>>,
    }

    struct ChannelLink(mpsc::Sender<(Request, mpsc::Sender<Reply>)>);

    impl HelperLink for ChannelLink {
        fn call(&mut self, request: &Request) -> io::Result<Reply> {
            let (tx, rx) = mpsc::channel();
            self.0
                .send((request.clone(), tx))
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
            rx.recv()
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    impl HelperConnector for UserConnector {
        fn connect(&mut self) -> Result<Box<dyn HelperLink>, ConnectError> {
            *self.connects.lock().unwrap() += 1;
            Ok(Box::new(ChannelLink(self.requests.clone())))
        }
    }

    /// The real install (T-372): the agent is not elevated, so the elevated pipe refuses it,
    /// and Task Manager has the foreground, so its own `SendInput` fails. The input goes
    /// through the user pipe and never pauses.
    fn unelevated_with_user_pipe() -> (RoutedSink<Local>, Arc<Mutex<Seen>>, UserPipe) {
        let seen = Arc::new(Mutex::new(Seen {
            fail_local: true,
            ..Seen::default()
        }));
        let elevated = Fake {
            seen: seen.clone(),
            mode: Arc::new(Mutex::new(Mode::Denied)),
        };
        let pipe = UserPipe::start();
        let s = RoutedSink::new(
            Local(seen.clone()),
            Box::new(FallbackConnector::new(Box::new(elevated), pipe.connector())),
        )
        .with_reporter(|_| {})
        .with_foreground(Box::new(crate::secure::uipi::tests::Fake::elevated(
            "Taskmgr.exe",
        )));
        (s, seen, pipe)
    }

    #[test]
    fn an_unelevated_agent_keeps_injecting_over_an_elevated_window() {
        let _g = crate::secure::uipi::tests::GLOBAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut s, seen, pipe) = unelevated_with_user_pipe();
        let t = Instant::now();
        for i in 0..100 {
            s.send_at(&[mouse()], t + Duration::from_millis(i)).unwrap();
        }
        assert_eq!(s.status(), SecureStatus::ElevatedWindowsOnly);
        assert_eq!(pipe.injected.lock().unwrap().len(), 100);
        assert!(seen.lock().unwrap().local.is_empty());
        assert_eq!(s.blocked_events(), 0, "no pause");
        assert_eq!(s.logged_transitions(), (0, 0));
        assert_eq!(*pipe.connects.lock().unwrap(), 1);
        // The cursor moves as input too: SetCursorPos would hit UIPI.
        assert!(!s.set_cursor_pos(10, 10).unwrap());
    }

    #[test]
    fn ctrl_alt_delete_is_never_asked_of_the_user_pipe() {
        let (mut s, _seen, pipe) = unelevated_with_user_pipe();
        let t = Instant::now();
        for i in [
            key(SC_CTRL, false, true),
            key(SC_ALT, false, true),
            key(SC_DELETE, true, true),
            key(SC_DELETE, true, false),
        ] {
            s.send_at(&[i], t).unwrap();
        }
        // The keys go out as keys (Windows ignores an injected Ctrl+Alt+Del); no SAS request,
        // which the user pipe would refuse anyway.
        assert_eq!(pipe.injected.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_protected_screen_on_the_user_pipe_is_one_quiet_pause() {
        // Fewer than the rate limit's burst: the fake helper sees real time.
        let (mut s, _seen, pipe) = unelevated_with_user_pipe();
        let t = Instant::now();
        s.send_at(&[mouse()], t).unwrap();
        *pipe.desktop.lock().unwrap() = "Winlogon".into();
        for i in 1..300 {
            s.send_at(&[mouse()], t + Duration::from_millis(i)).unwrap();
        }
        assert_eq!(
            pipe.injected.lock().unwrap().len(),
            1,
            "nothing on Winlogon"
        );
        *pipe.desktop.lock().unwrap() = "Default".into();
        s.send_at(&[mouse()], t + Duration::from_secs(2)).unwrap();
        assert_eq!(pipe.injected.lock().unwrap().len(), 2);
        assert_eq!(s.logged_transitions(), (1, 1));
    }

    /// The log of the real PC (T-372): every other event failed under UIPI, each failure
    /// opened an episode and the next success closed it, 3,882 pairs of lines in two minutes.
    #[test]
    fn a_flapping_pause_logs_once_per_kind_per_period() {
        let _g = crate::secure::uipi::tests::GLOBAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut s, seen, _) = uipi_sink(Mode::Missing, "HYP.exe");
        let t = Instant::now();
        for i in 0..3882u64 {
            let at = t + Duration::from_millis(i * 31);
            seen.lock().unwrap().fail_local = true;
            s.send_at(&[mouse()], at).unwrap();
            seen.lock().unwrap().fail_local = false;
            s.send_at(&[mouse()], at + Duration::from_millis(1))
                .unwrap();
        }
        let (pauses, resumes) = s.logged_transitions();
        // ~120 s: one line of each kind per 30 s period.
        assert!((1..=5).contains(&pauses), "{pauses}");
        assert!((1..=5).contains(&resumes), "{resumes}");
    }

    proptest::proptest! {
        /// Whatever the keys, nothing but Deletes is ever dropped, and a SAS only appears
        /// when Ctrl and Alt are held.
        #[test]
        fn only_deletes_are_dropped(
            keys in proptest::collection::vec((0u8..4, proptest::bool::ANY, proptest::bool::ANY), 0..40)
        ) {
            let mut chord = SasChord::default();
            let inputs: Vec<WinInput> = keys
                .iter()
                .map(|&(k, ext, down)| {
                    let scan = [SC_CTRL, SC_ALT, SC_DELETE, 0x1E][usize::from(k)];
                    key(scan, ext, down)
                })
                .collect();
            let split = chord.split(&inputs);
            let kept_other = split.inputs.iter().filter(|i| !matches!(i, WinInput::Keyboard { scan: SC_DELETE, .. })).count();
            let all_other = inputs.iter().filter(|i| !matches!(i, WinInput::Keyboard { scan: SC_DELETE, .. })).count();
            proptest::prop_assert_eq!(kept_other, all_other);
            let delete_down = inputs.iter().any(|i| matches!(i, WinInput::Keyboard { scan: SC_DELETE, flags, .. } if flags & KEYEVENTF_KEYUP == 0));
            proptest::prop_assert!(!split.sas || delete_down);
        }
    }
}
