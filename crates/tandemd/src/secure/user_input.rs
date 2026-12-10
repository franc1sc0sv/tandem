//! Input over elevated windows for an agent that is not elevated (T-372).
//!
//! The helper's input pipe ([`super::helper_pipe_name`]) is for SYSTEM and elevated
//! administrators only, because it reaches the secure desktop (it can click "Yes" on a UAC
//! prompt). The real install runs the per-user agent unelevated: it could not open that pipe,
//! so while an elevated window had the foreground UIPI stopped every event and the cursor
//! vanished. The helper now serves a second pipe, `tandem-secure-user-<session>`, open to the
//! session's user at medium integrity (the same hardening as the hidden-screens pipe of T-370),
//! and only for this:
//!
//! - **Only input records** ([`Request::Inject`]) after the hello: no Ctrl+Alt+Del, nothing
//!   else; anything that is not a valid frame ends the connection.
//! - **Only the `Default` desktop**: the serving thread is attached to it for good (Windows
//!   itself keeps its `SendInput` off `Winlogon` and the screen saver) and a batch is refused
//!   while another desktop has the input. UAC prompts, the lock screen and the sign-in screen
//!   stay behind the elevated pipe.
//! - **Size and rate limits**: at most [`MAX_BATCH`] records per request and a token bucket of
//!   [`RATE`] records per second with bursts of [`BURST`]: a mouse at 1000 Hz uses a fifth.
//! - **Same session**, a hello within the client limit of T-370, and the agent checks that the
//!   server is LocalSystem.
//!
//! The trade-off is in DECISIONS (2026-12-09): a process of the same user can now type into its
//! own elevated windows on the normal desktop, which is what any UIAccess program already does
//! and what UAC (not a security boundary for a same-user administrator) does not promise to
//! prevent; it can never answer a UAC prompt or the lock screen.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use tandem_input::windows::emulate::{InputSink, WinInput};

use super::protocol::{PROTOCOL_VERSION, Reply, Request, WireInput, read_frame, write_frame};

/// Records per request: a batch is one event (a key, a click) or a modifier sync.
pub const MAX_BATCH: usize = 64;
/// Records per second the bucket refills.
pub const RATE: f64 = 5000.0;
/// Records the bucket holds.
pub const BURST: f64 = 500.0;
/// The only desktop this pipe injects on.
pub const DEFAULT_DESKTOP: &str = "Default";

/// What the helper answers to a batch while another desktop has the input: the agent counts
/// it quietly instead of an error per event.
pub fn off_default(expected: usize) -> Reply {
    Reply::Blocked {
        sent: 0,
        expected: u32::try_from(expected).unwrap_or(u32::MAX),
    }
}

/// The user input pipe in session `session`.
pub fn user_pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\tandem-secure-user-{session}")
}

/// A token bucket of records.
#[derive(Debug, Clone)]
pub struct RateLimit {
    rate: f64,
    burst: f64,
    tokens: f64,
    at: Option<Instant>,
}

impl RateLimit {
    pub fn new(rate: f64, burst: f64) -> Self {
        RateLimit {
            rate,
            burst,
            tokens: burst,
            at: None,
        }
    }

    /// Takes `n` records at `now`; `false` (and nothing taken) if the bucket lacks them.
    pub fn take(&mut self, n: usize, now: Instant) -> bool {
        if let Some(at) = self.at {
            let dt = now.saturating_duration_since(at).as_secs_f64();
            self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        }
        self.at = Some(now);
        let n = n as f64;
        if n > self.tokens {
            return false;
        }
        self.tokens -= n;
        true
    }
}

impl Default for RateLimit {
    fn default() -> Self {
        RateLimit::new(RATE, BURST)
    }
}

/// A record as Tandem's emulator makes it: only the flags `SendInput` documents.
fn plausible(input: &WireInput) -> bool {
    match *input {
        // EXTENDEDKEY, KEYUP, UNICODE, SCANCODE.
        WireInput::Keyboard { flags, .. } => flags & !0x000F == 0,
        // MOVE ... ABSOLUTE (0x0001..=0x8000).
        WireInput::Mouse { flags, .. } => flags & !0xFFFF == 0,
    }
}

/// The helper's side of the user input pipe.
pub struct UserInputServer<S: InputSink> {
    sink: S,
    limit: RateLimit,
    /// Name of the desktop that has the input now.
    input_desktop: Box<dyn FnMut() -> io::Result<String>>,
}

impl<S: InputSink> UserInputServer<S> {
    pub fn new(sink: S, input_desktop: Box<dyn FnMut() -> io::Result<String>>) -> Self {
        UserInputServer {
            sink,
            limit: RateLimit::default(),
            input_desktop,
        }
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// One request of a client that already said hello.
    pub fn handle(&mut self, request: Request, now: Instant) -> Reply {
        match request {
            Request::Hello { protocol } if protocol == PROTOCOL_VERSION => Reply::Ok,
            Request::Hello { .. } => Reply::Version {
                protocol: PROTOCOL_VERSION,
            },
            Request::Inject(wire) => self.inject(&wire, now),
            Request::Sas => Reply::Failed("not on this pipe: it needs the elevated agent".into()),
        }
    }

    fn inject(&mut self, wire: &[WireInput], now: Instant) -> Reply {
        if wire.is_empty() {
            return Reply::Ok;
        }
        if wire.len() > MAX_BATCH {
            return Reply::Failed(format!("{} records in one request", wire.len()));
        }
        if !wire.iter().all(plausible) {
            return Reply::Failed("records with unknown flags".into());
        }
        if !self.limit.take(wire.len(), now) {
            return Reply::Failed("over the rate limit".into());
        }
        match (self.input_desktop)() {
            Ok(name) if name.eq_ignore_ascii_case(DEFAULT_DESKTOP) => {}
            Ok(_) => return off_default(wire.len()),
            Err(e) => return Reply::Failed(format!("the input desktop: {e}")),
        }
        let inputs: Vec<WinInput> = wire.iter().map(WinInput::from).collect();
        Reply::from_send(self.sink.send(&inputs))
    }

    /// Serves one client until it closes. Nothing is injected before the hello; `activity` is
    /// called after each request with whether the client already said hello (the Windows side
    /// moves its deadline: [`client_limit`]).
    pub fn serve(
        &mut self,
        stream: &mut (impl Read + Write),
        activity: &mut dyn FnMut(bool),
    ) -> io::Result<()> {
        let mut said_hello = false;
        while let Some(request) = read_frame::<Request>(stream)? {
            let is_hello = matches!(request, Request::Hello { .. });
            let reply = if said_hello || is_hello {
                self.handle(request, Instant::now())
            } else {
                Reply::Failed("the first request must be the hello".into())
            };
            said_hello |= is_hello && reply == Reply::Ok;
            activity(said_hello);
            write_frame(stream, &reply)?;
        }
        Ok(())
    }
}

/// Time a client of the user pipe has to say hello (the T-370 client limit).
pub const HELLO_LIMIT: Duration = super::rescue::CLIENT_LIMIT;
/// Silence after which a greeted client is dropped: the pipe has one instance, and a process
/// that greets and then sits on it would keep the agent out. The agent reconnects by itself
/// at its next event.
pub const IDLE_LIMIT: Duration = Duration::from_secs(30);

/// How long a client may stay silent: until its hello, then between requests.
pub fn client_limit(greeted: bool) -> Duration {
    if greeted { IDLE_LIMIT } else { HELLO_LIMIT }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use tandem_input::windows::TANDEM_EXTRA_INFO;
    use tandem_input::windows::emulate::{Desktop, EmulateError};

    use super::*;

    #[derive(Default)]
    struct Sent(Rc<RefCell<Vec<WinInput>>>);

    impl InputSink for Sent {
        fn send(&mut self, inputs: &[WinInput]) -> Result<(), EmulateError> {
            self.0.borrow_mut().extend_from_slice(inputs);
            Ok(())
        }
        fn desktop(&self) -> Result<Desktop, EmulateError> {
            Err(EmulateError::NoDesktop)
        }
        fn cursor_pos(&self) -> Option<(i32, i32)> {
            None
        }
    }

    fn mouse() -> WireInput {
        WireInput::Mouse {
            dx: 1,
            dy: 1,
            data: 0,
            flags: 0x8001,
            extra_info: TANDEM_EXTRA_INFO as u64,
        }
    }

    struct Rig {
        server: UserInputServer<Sent>,
        sent: Rc<RefCell<Vec<WinInput>>>,
        desktop: Rc<RefCell<String>>,
    }

    fn rig() -> Rig {
        let sent = Rc::new(RefCell::new(Vec::new()));
        let desktop = Rc::new(RefCell::new(DEFAULT_DESKTOP.to_owned()));
        let d = desktop.clone();
        Rig {
            server: UserInputServer::new(
                Sent(sent.clone()),
                Box::new(move || Ok(d.borrow().clone())),
            ),
            sent,
            desktop,
        }
    }

    #[test]
    fn input_records_are_injected_on_the_default_desktop() {
        let mut r = rig();
        let now = Instant::now();
        assert_eq!(
            r.server.handle(Request::Inject(vec![mouse()]), now),
            Reply::Ok
        );
        assert_eq!(r.sent.borrow().len(), 1);
    }

    #[test]
    fn never_on_the_secure_desktop() {
        let mut r = rig();
        for desk in ["Winlogon", "Screen-saver"] {
            *r.desktop.borrow_mut() = desk.into();
            assert_eq!(
                r.server
                    .handle(Request::Inject(vec![mouse()]), Instant::now()),
                off_default(1)
            );
        }
        assert!(r.sent.borrow().is_empty());
    }

    #[test]
    fn a_crafted_non_input_message_is_refused() {
        let mut r = rig();
        let now = Instant::now();
        // Ctrl+Alt+Del is for the elevated pipe only.
        assert!(matches!(
            r.server.handle(Request::Sas, now),
            Reply::Failed(_)
        ));
        // Records with flags Tandem never sends.
        let odd = WireInput::Keyboard {
            vk: 0,
            scan: 0x1E,
            flags: 0x8000_0000,
            extra_info: 0,
        };
        assert!(matches!(
            r.server.handle(Request::Inject(vec![odd]), now),
            Reply::Failed(_)
        ));
        // Too many records at once.
        assert!(matches!(
            r.server
                .handle(Request::Inject(vec![mouse(); MAX_BATCH + 1]), now),
            Reply::Failed(_)
        ));
        assert!(r.sent.borrow().is_empty());
    }

    #[test]
    fn a_burst_over_the_limit_is_refused_and_the_bucket_refills() {
        let mut r = rig();
        let t0 = Instant::now();
        let batch = vec![mouse(); MAX_BATCH];
        let mut accepted = 0;
        let mut refused = 0;
        for _ in 0..20 {
            match r.server.handle(Request::Inject(batch.clone()), t0) {
                Reply::Ok => accepted += 1,
                Reply::Failed(_) => refused += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(accepted, (BURST as usize) / MAX_BATCH);
        assert_eq!(refused, 20 - accepted);
        assert_eq!(r.sent.borrow().len(), accepted * MAX_BATCH);
        // A tenth of a second later there is room again (500 records).
        assert_eq!(
            r.server
                .handle(Request::Inject(batch), t0 + Duration::from_millis(100)),
            Reply::Ok
        );
    }

    #[test]
    fn a_fast_mouse_fits_in_the_rate() {
        let mut limit = RateLimit::default();
        let t0 = Instant::now();
        // 1000 Hz for ten seconds, one record each.
        for i in 0..10_000u64 {
            assert!(limit.take(1, t0 + Duration::from_millis(i)));
        }
    }

    /// Reads requests from a buffer and keeps the replies.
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

    fn duplex(requests: &[Request]) -> Duplex {
        let mut input = Vec::new();
        for r in requests {
            write_frame(&mut input, r).unwrap();
        }
        Duplex {
            input: io::Cursor::new(input),
            output: Vec::new(),
        }
    }

    fn replies(d: &Duplex) -> Vec<Reply> {
        let mut c = io::Cursor::new(d.output.clone());
        let mut out = Vec::new();
        while let Some(r) = read_frame::<Reply>(&mut c).unwrap() {
            out.push(r);
        }
        out
    }

    #[test]
    fn nothing_is_injected_before_the_hello() {
        let mut r = rig();
        let mut d = duplex(&[
            Request::Inject(vec![mouse()]),
            Request::Hello {
                protocol: PROTOCOL_VERSION,
            },
            Request::Inject(vec![mouse()]),
        ]);
        let mut greeted = Vec::new();
        r.server.serve(&mut d, &mut |g| greeted.push(g)).unwrap();
        let got = replies(&d);
        assert!(matches!(got[0], Reply::Failed(_)));
        assert_eq!(got[1..], [Reply::Ok, Reply::Ok]);
        assert_eq!(greeted, [false, true, true], "each request is activity");
        assert_eq!(r.sent.borrow().len(), 1);
    }

    #[test]
    fn bytes_that_are_not_a_request_end_the_connection() {
        let mut r = rig();
        let mut garbage = Vec::new();
        garbage.extend_from_slice(&4u32.to_le_bytes());
        garbage.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        let mut d = Duplex {
            input: io::Cursor::new(garbage),
            output: Vec::new(),
        };
        assert!(r.server.serve(&mut d, &mut |_| {}).is_err());
        // A frame over the size limit is refused before reading it.
        let mut d = Duplex {
            input: io::Cursor::new(u32::MAX.to_le_bytes().to_vec()),
            output: Vec::new(),
        };
        assert!(r.server.serve(&mut d, &mut |_| {}).is_err());
        assert!(r.sent.borrow().is_empty());
    }

    #[test]
    fn a_greeted_client_that_goes_quiet_is_dropped_later_than_a_silent_one() {
        assert_eq!(client_limit(false), HELLO_LIMIT);
        assert_eq!(client_limit(true), IDLE_LIMIT);
        assert!(IDLE_LIMIT > HELLO_LIMIT);
    }

    #[test]
    fn the_pipe_is_per_session_and_apart_from_the_elevated_one() {
        assert_eq!(user_pipe_name(1), r"\\.\pipe\tandem-secure-user-1");
        assert_ne!(user_pipe_name(1), super::super::helper_pipe_name(1));
    }
}
