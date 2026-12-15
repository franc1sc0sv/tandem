//! Input injection on Windows with `SendInput`.
//!
//! [`Emulator`] translates each [`InputEvent`] into [`WinInput`] records (a portable mirror
//! of Win32's `INPUT` structure) and hands them to an [`InputSink`]. The translation
//! lives here and is tested on Linux; [`SendInputSink`] (Windows only) is the real sender.
//!
//! Decisions (docs/research/input-engine.md):
//! - Keys by **scancode** (`KEYEVENTF_SCANCODE`, + `EXTENDEDKEY` for the E0 ones): that way the
//!   system applies its own layout and ES/LatAm, AltGr and dead keys work.
//! - **Absolute** mouse over the virtual desktop (`MOVE|ABSOLUTE|VIRTUALDESK`): `SendInput`'s
//!   relative movement goes through pointer acceleration. The position
//!   is kept in `f64`, so deltas of less than a pixel accumulate instead of being lost.
//! - **Plain movement with `SetCursorPos`** (T-358): each `SendInput` waits for every
//!   low-level hook of the system and costs 0.4–1.5 ms on the PC; `SetCursorPos` does not go
//!   through them and costs ~10 µs, in exact physical pixels. Windows still sends
//!   `WM_MOUSEMOVE`. With a button held (a drag) the movement goes with `SendInput`, so apps
//!   get it as input, and so does one every [`INPUT_KEEPALIVE`], so Windows counts activity
//!   (no screen saver or lock while only the mouse moves).
//! - Wheel with `mouseData` in `WHEEL_DELTA` units (120), which admits fractions.
//! - Everything injected carries [`TANDEM_EXTRA_INFO`] in `dwExtraInfo`.
//! - **A cursor without a mouse:** Windows does not draw the cursor when no mouse is
//!   connected (the keyboard and mouse hub is on the other machine), and what `SendInput`
//!   injects does not change that. While the focus is here and the cursor is not
//!   drawn, MouseKeys is turned on ([`InputSink::force_cursor`]): with it Windows counts a
//!   mouse and draws the cursor. On leaving, the user's setting comes back.
//! - **Cursor watchdog** (T-372): while the focus is here, every [`CURSOR_CHECK_EVERY`] (also
//!   without events, through [`Emulator::watch`]) it asks again how the cursor is. Hidden
//!   while MouseKeys is already on means the trick was undone (the user's shortcut, another
//!   app): it is applied again. Suppressed (`CURSOR_SUPPRESSED`, Windows hides it after touch
//!   or pen input until the mouse moves) gets one absolute move as real input, where the
//!   cursor really is. At most [`MAX_CURSOR_REPAIRS`] per streak, with a doubling wait. Each
//!   kind is logged once per stay.

#[cfg(windows)]
mod sys;

#[cfg(windows)]
pub use sys::{SendInputSink, displays, rescue_screens, set_per_monitor_v2_dpi_awareness};

use crate::event::{
    Button, HidUsage, InputEvent, KeyState, ModifierKey, Modifiers, Pressed, Scroll, keymap,
};
use std::time::{Duration, Instant};

use crate::geometry::{Point, Rect};
use crate::windows::TANDEM_EXTRA_INFO;

// Constants of winuser.h, repeated here so the translation is portable. A test
// on Windows checks that they match those of the `windows` crate.
pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_SCANCODE: u32 = 0x0008;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
pub const MOUSEEVENTF_XDOWN: u32 = 0x0080;
pub const MOUSEEVENTF_XUP: u32 = 0x0100;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const XBUTTON1: u32 = 0x0001;
pub const XBUTTON2: u32 = 0x0002;
/// `VK_PAUSE`: Pause has no simple scancode (it is the sequence E1 1D 45) and the bare 0x45
/// that Chromium's Windows table gives is interpreted as Num Lock.
pub const VK_PAUSE: u16 = 0x13;

/// `MOUSEKEYS.dwFlags` (winuser.h).
pub const MKF_MOUSEKEYSON: u32 = 0x01;
pub const MKF_AVAILABLE: u32 = 0x02;
pub const MKF_REPLACENUMBERS: u32 = 0x80;

/// The MouseKeys flags that make Windows draw the cursor without touching how the keypad
/// types: MouseKeys acts on the keypad only in the Num Lock state the user is not using
/// (with it on, the keypad keeps typing digits; with it off, keeps being arrows). No
/// hotkey, sound or tray icon.
pub fn forced_mousekeys_flags(num_lock_on: bool) -> u32 {
    let replace = if num_lock_on { 0 } else { MKF_REPLACENUMBERS };
    MKF_MOUSEKEYSON | MKF_AVAILABLE | replace
}

/// With movement through `SetCursorPos`, one in this period goes through `SendInput` anyway:
/// only real input resets Windows's idle time.
pub const INPUT_KEEPALIVE: Duration = Duration::from_millis(500);

/// How often, while the focus is here, it checks again whether the cursor is drawn (a
/// mouse that was unplugged or plugged in).
pub const CURSOR_CHECK_EVERY: Duration = Duration::from_secs(1);

/// Repairs of a cursor that stays hidden or suppressed, per stay: after them the watchdog stops
/// (MouseKeys or a move that does not help once will not help every second). They come with a
/// doubling wait (1, 2, 4, 8 s); a cursor drawn again or a new stay starts over.
pub const MAX_CURSOR_REPAIRS: u64 = 5;

/// Range of `SendInput`'s normalized absolute coordinates.
const ABS_SCALE: i64 = 65_536;

/// Trackpad pixels equivalent to one wheel notch (120). It is what Chromium
/// scrolls on Windows per notch at 100 % scale; refine it on real hardware.
pub const PIXELS_PER_NOTCH: f64 = 100.0;
const WHEEL_DELTA: f64 = 120.0;

/// A Win32 `INPUT` record, without depending on the `windows` crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinInput {
    Keyboard {
        vk: u16,
        scan: u16,
        flags: u32,
        extra_info: usize,
    },
    Mouse {
        dx: i32,
        dy: i32,
        /// Wheel delta (signed, as Win32 stores it) or X button.
        data: u32,
        flags: u32,
        extra_info: usize,
    },
}

impl WinInput {
    fn key(scan: u16, flags: u32) -> Self {
        WinInput::Keyboard {
            vk: 0,
            scan,
            flags,
            extra_info: TANDEM_EXTRA_INFO,
        }
    }

    fn mouse(dx: i32, dy: i32, data: u32, flags: u32) -> Self {
        WinInput::Mouse {
            dx,
            dy,
            data,
            flags,
            extra_info: TANDEM_EXTRA_INFO,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmulateError {
    #[error("key {0:?} has no scancode on Windows")]
    UnmappedKey(HidUsage),
    #[error("Windows does not have button {0}")]
    UnsupportedButton(u8),
    #[error("the desktop has no screens")]
    NoDesktop,
    /// `SendInput` accepted fewer events than requested: typically UIPI (the active
    /// window belongs to a process with higher integrity) or the secure desktop.
    #[error("SendInput injected {sent} of {expected} events (UIPI or secure desktop?)")]
    Blocked { sent: usize, expected: usize },
    #[error("{op} failed: {message} ({code:#010X})")]
    Os {
        op: &'static str,
        code: u32,
        message: String,
    },
}

/// The desktop's screens, in physical pixels (Per-Monitor-V2 process).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desktop {
    /// Rectangle that encloses all of them (`SM_*VIRTUALSCREEN`): the base of `VIRTUALDESK`.
    pub virtual_rect: Rect,
    /// Each monitor. There may be gaps inside `virtual_rect` where there is no screen.
    pub monitors: Vec<Rect>,
}

impl Desktop {
    /// Takes the point to the nearest pixel that is on some monitor, so that the
    /// internal position does not get lost in a gap of the virtual desktop.
    fn clamp(&self, p: Point) -> Point {
        let mut best: Option<(f64, Point)> = None;
        for m in &self.monitors {
            if m.contains(p) {
                return p;
            }
            let c = m.clamp(p);
            let d = (c.x - p.x).hypot(c.y - p.y);
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, c));
            }
        }
        best.map_or_else(|| self.virtual_rect.clamp(p), |(_, c)| c)
    }

    /// Pixel → normalized coordinate 0–65535 of `VIRTUALDESK`. Windows converts back
    /// with `n * width / 65536` truncated; rounding up lands exactly.
    fn normalize(&self, px: i32, py: i32) -> (i32, i32) {
        let r = &self.virtual_rect;
        (
            normalize_axis(px, r.x, r.width),
            normalize_axis(py, r.y, r.height),
        )
    }
}

fn normalize_axis(p: i32, origin: i32, size: u32) -> i32 {
    let size = i64::from(size.max(1));
    let off = (i64::from(p) - i64::from(origin)).clamp(0, size - 1);
    let n = (off * ABS_SCALE + size - 1) / size;
    // `n` is in 0..=65535 by construction; the clamp only documents the range.
    n.clamp(0, ABS_SCALE - 1) as i32
}

/// How Windows has the cursor (`GetCursorInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorState {
    /// `CURSOR_SHOWING`: drawn.
    Showing,
    /// Neither flag: not drawn (no mouse, or someone hid it).
    Hidden,
    /// `CURSOR_SUPPRESSED`: hidden after touch or pen input until mouse input arrives.
    Suppressed,
}

/// What the emulator needs from the system. On Windows it is [`SendInputSink`].
pub trait InputSink {
    /// Injects the events in a single call, without interleaving with physical input.
    fn send(&mut self, inputs: &[WinInput]) -> Result<(), EmulateError>;
    fn desktop(&self) -> Result<Desktop, EmulateError>;
    /// Real position of the cursor, to notice if another one (the local mouse) moved it.
    fn cursor_pos(&self) -> Option<(i32, i32)>;
    /// Windows is not drawing the cursor (`GetCursorInfo` without `CURSOR_SHOWING`).
    fn cursor_hidden(&self) -> bool {
        false
    }
    /// The cursor's state; by default only [`InputSink::cursor_hidden`] is known.
    fn cursor_state(&self) -> CursorState {
        if self.cursor_hidden() {
            CursorState::Hidden
        } else {
            CursorState::Showing
        }
    }
    /// Puts the cursor at `(x, y)` without going through the input hooks (`SetCursorPos`).
    /// `Ok(false)`: it cannot here (the input goes through another desktop); use `send`.
    fn set_cursor_pos(&mut self, _x: i32, _y: i32) -> Result<bool, EmulateError> {
        Ok(false)
    }
    /// `true`: make Windows draw the cursor even without a mouse (MouseKeys). `false`: put
    /// back what the user had. Idempotent.
    fn force_cursor(&mut self, _on: bool) -> Result<(), EmulateError> {
        Ok(())
    }
}

/// Injection state: cursor position with fractions, wheel remainders and what
/// was left pressed.
pub struct Emulator<S: InputSink> {
    sink: S,
    desktop: Desktop,
    pos: Point,
    /// Last pixel sent; if the real cursor is no longer there, someone else moved it.
    last_px: Option<(i32, i32)>,
    wheel_rest: (f64, f64),
    pressed: Pressed,
    /// The cursor is on this machine (between the Enter and the Leave).
    focus: bool,
    /// MouseKeys is on because of us.
    forced: bool,
    /// When it was last checked whether the cursor is drawn.
    checked_at: Option<Instant>,
    /// When a movement last went through `SendInput` ([`INPUT_KEEPALIVE`]).
    sent_input_at: Option<Instant>,
    /// What the watchdog already logged in this stay (hidden again, suppressed).
    logged: (bool, bool),
    /// Times the watchdog had to repair the cursor (tests and logs).
    repairs: u64,
    /// Repairs since the cursor was last drawn, and when the next one may come.
    streak: u64,
    next_repair: Option<Instant>,
}

impl<S: InputSink> Emulator<S> {
    pub fn new(sink: S) -> Result<Self, EmulateError> {
        let desktop = checked(sink.desktop()?)?;
        let pos = sink
            .cursor_pos()
            .map_or_else(|| center(&desktop.virtual_rect), px_center);
        Ok(Self {
            sink,
            desktop,
            pos,
            last_px: None,
            wheel_rest: (0.0, 0.0),
            pressed: Pressed::new(),
            focus: false,
            forced: false,
            checked_at: None,
            sent_input_at: None,
            logged: (false, false),
            repairs: 0,
            streak: 0,
            next_repair: None,
        })
    }

    /// The cursor arrives at this machine (`true`) or leaves it. While it is here, the
    /// cursor has to be seen even if Windows has no mouse.
    pub fn set_focus(&mut self, here: bool) -> Result<(), EmulateError> {
        self.set_focus_at(here, Instant::now())
    }

    pub fn set_focus_at(&mut self, here: bool, now: Instant) -> Result<(), EmulateError> {
        self.focus = here;
        self.checked_at = None;
        self.logged = (false, false);
        self.streak = 0;
        self.next_repair = None;
        if here {
            self.check_cursor(now)
        } else if self.forced {
            self.forced = false;
            self.sink.force_cursor(false)
        } else {
            Ok(())
        }
    }

    /// Whether MouseKeys is on because of us.
    pub fn cursor_forced(&self) -> bool {
        self.forced
    }

    /// Times the watchdog repaired the cursor (MouseKeys again, or a move for a suppressed one).
    pub fn cursor_repairs(&self) -> u64 {
        self.repairs
    }

    /// The watchdog without an event (the injection thread calls it while idle).
    pub fn watch(&mut self) -> Result<(), EmulateError> {
        self.watch_at(Instant::now())
    }

    pub fn watch_at(&mut self, now: Instant) -> Result<(), EmulateError> {
        self.check_cursor(now)
    }

    /// With the focus here, makes sure Windows draws the cursor: MouseKeys the first time it
    /// is hidden (T-358), again if it is hidden although MouseKeys is on, and one real mouse
    /// input if it is suppressed. At most once per [`CURSOR_CHECK_EVERY`].
    fn check_cursor(&mut self, now: Instant) -> Result<(), EmulateError> {
        if !self.focus {
            return Ok(());
        }
        if self
            .checked_at
            .is_some_and(|at| now.saturating_duration_since(at) < CURSOR_CHECK_EVERY)
        {
            return Ok(());
        }
        self.checked_at = Some(now);
        match self.sink.cursor_state() {
            CursorState::Showing => {
                self.streak = 0;
                self.next_repair = None;
                Ok(())
            }
            CursorState::Hidden if !self.forced => {
                self.sink.force_cursor(true)?;
                self.forced = true;
                tandem_journal::record(
                    "input.cursor.force",
                    tandem_journal::json!({"action": "force_on", "cause": "hidden"}),
                );
                // Not drawn yet (no mouse that MouseKeys convinces, or it takes a moment): one
                // real mouse input so Windows registers a mouse now, not on the next tick (T-375).
                if self.sink.cursor_state() != CursorState::Showing {
                    self.nudge(now)?;
                }
                Ok(())
            }
            CursorState::Hidden => {
                if !self.repair_due(now) {
                    return Ok(());
                }
                if !self.logged.0 {
                    self.logged.0 = true;
                    tracing::warn!(
                        "the cursor is hidden although MouseKeys was on; applying it again"
                    );
                }
                tandem_journal::record(
                    "input.cursor.force",
                    tandem_journal::json!({"action": "repair", "cause": "hidden_again", "streak": self.streak}),
                );
                // `force_cursor(true)` is idempotent while ours is on: off and on again.
                self.sink.force_cursor(false)?;
                self.sink.force_cursor(true)
            }
            CursorState::Suppressed => {
                if !self.repair_due(now) {
                    return Ok(());
                }
                if !self.logged.1 {
                    self.logged.1 = true;
                    tracing::info!("the cursor is suppressed (touch or pen); sending mouse input");
                }
                tandem_journal::record(
                    "input.cursor.force",
                    tandem_journal::json!({"action": "nudge", "cause": "suppressed", "streak": self.streak}),
                );
                self.nudge(now)
            }
        }
    }

    /// Whether a repair may run now ([`MAX_CURSOR_REPAIRS`], doubling wait); counts it if so.
    fn repair_due(&mut self, now: Instant) -> bool {
        if self.streak >= MAX_CURSOR_REPAIRS || self.next_repair.is_some_and(|t| now < t) {
            return false;
        }
        self.streak += 1;
        self.repairs += 1;
        let wait = CURSOR_CHECK_EVERY * (1u32 << self.streak.min(16));
        self.next_repair = Some(now + wait);
        if self.streak == MAX_CURSOR_REPAIRS {
            tandem_journal::record(
                "input.cursor.force",
                tandem_journal::json!({"action": "gave_up", "repairs": self.streak}),
            );
            tracing::warn!(
                repairs = self.streak,
                "the cursor stays hidden; the watchdog stops until it is drawn or the focus comes back"
            );
        }
        true
    }

    /// One absolute move to where the cursor really is, as input: only mouse input ends a
    /// suppressed cursor (`SetCursorPos` does not), and the cursor must not jump back to the
    /// last pixel Tandem injected if the user moved it since.
    fn nudge(&mut self, now: Instant) -> Result<(), EmulateError> {
        let px = self
            .sink
            .cursor_pos()
            .or(self.last_px)
            .unwrap_or((self.pos.x.floor() as i32, self.pos.y.floor() as i32));
        self.pos = self.desktop.clamp(px_center(px));
        self.last_px = Some(px);
        let (nx, ny) = self.desktop.normalize(px.0, px.1);
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        self.send(&[WinInput::mouse(nx, ny, 0, flags)])?;
        self.sent_input_at = Some(now);
        Ok(())
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Internal position of the cursor, with fractions.
    pub fn position(&self) -> Point {
        self.pos
    }

    /// What was injected pressed and has not been released.
    pub fn pressed(&self) -> &Pressed {
        &self.pressed
    }

    /// Reads the screens again; call it with `WM_DISPLAYCHANGE`.
    pub fn refresh_desktop(&mut self) -> Result<(), EmulateError> {
        self.desktop = checked(self.sink.desktop()?)?;
        self.pos = self.desktop.clamp(self.pos);
        self.last_px = None;
        Ok(())
    }

    /// Injects an event. If it fails, the pressed-keys state does not change.
    pub fn emulate(&mut self, event: &InputEvent) -> Result<(), EmulateError> {
        let inputs = match *event {
            InputEvent::Key { usage, state } => vec![key_input(usage, state)?],
            InputEvent::Button { button, state } => vec![button_input(button, state)?],
            InputEvent::MotionRelative { dx, dy } => {
                self.check_cursor(Instant::now())?;
                self.resync();
                let p = Point::new(self.pos.x + dx, self.pos.y + dy);
                return self.move_to(p);
            }
            InputEvent::MotionAbsolute { x, y } => {
                self.check_cursor(Instant::now())?;
                return self.move_to(Point::new(x, y));
            }
            InputEvent::Scroll(scroll) => self.scroll_inputs(scroll),
            InputEvent::Modifiers(target) => return self.sync_modifiers(target),
        };
        self.send(&inputs)?;
        if matches!(event, InputEvent::Key { .. }) {
            // With "hide pointer while typing" Windows hides the cursor on a key and only
            // mouse input brings it back; `SetCursorPos` does not count (T-386). The next
            // move goes as input so the cursor shows at once, not on the next keepalive.
            self.sent_input_at = None;
        }
        self.pressed.record(event);
        Ok(())
    }

    /// Releases everything that was injected pressed: on leaving the screen, on
    /// disconnecting or on timeout.
    pub fn release_all(&mut self) -> Result<(), EmulateError> {
        let mut pending = self.pressed.clone();
        let events = pending.release_all();
        self.send_presses(&events)?;
        self.pressed = pending;
        Ok(())
    }

    /// Takes the modifiers to the requested state: first releases, then presses.
    fn sync_modifiers(&mut self, target: Modifiers) -> Result<(), EmulateError> {
        let current = self.pressed.modifiers();
        let change = |m: ModifierKey, state| InputEvent::Key {
            usage: m.usage(),
            state,
        };
        let events: Vec<_> = current
            .iter()
            .filter(|m| !target.contains(*m))
            .map(|m| change(m, KeyState::Released))
            .chain(
                target
                    .iter()
                    .filter(|m| !current.contains(*m))
                    .map(|m| change(m, KeyState::Pressed)),
            )
            .collect();
        self.send_presses(&events)?;
        for e in &events {
            self.pressed.record(e);
        }
        Ok(())
    }

    /// Injects in a single call a series of key or button events.
    fn send_presses(&mut self, events: &[InputEvent]) -> Result<(), EmulateError> {
        let inputs = events
            .iter()
            .filter_map(|e| match *e {
                InputEvent::Key { usage, state } => Some(key_input(usage, state)),
                InputEvent::Button { button, state } => Some(button_input(button, state)),
                _ => None,
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.send(&inputs)
    }

    /// If the real cursor is not where we left it, it starts from where it is.
    fn resync(&mut self) {
        if let (Some(real), Some(last)) = (self.sink.cursor_pos(), self.last_px)
            && real != last
        {
            self.pos = px_center(real);
            self.last_px = Some(real);
        }
    }

    fn move_to(&mut self, p: Point) -> Result<(), EmulateError> {
        if !(p.x.is_finite() && p.y.is_finite()) {
            return Ok(());
        }
        self.pos = self.desktop.clamp(p);
        let px = (self.pos.x.floor() as i32, self.pos.y.floor() as i32);
        // Without a pixel change there is nothing to send: the fraction stays accumulated.
        if self.last_px == Some(px) {
            return Ok(());
        }
        let now = Instant::now();
        let keepalive_due = self
            .sent_input_at
            .is_none_or(|at| now.saturating_duration_since(at) >= INPUT_KEEPALIVE);
        if !self.pressed.any_button() && !keepalive_due && self.sink.set_cursor_pos(px.0, px.1)? {
            self.last_px = Some(px);
            return Ok(());
        }
        let (nx, ny) = self.desktop.normalize(px.0, px.1);
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        self.send(&[WinInput::mouse(nx, ny, 0, flags)])?;
        self.sent_input_at = Some(now);
        self.last_px = Some(px);
        Ok(())
    }

    fn scroll_inputs(&mut self, scroll: Scroll) -> Vec<WinInput> {
        let (dx, dy) = match scroll {
            Scroll::Wheel { dx_v120, dy_v120 } => (dx_v120, dy_v120),
            Scroll::Pixels { dx, dy } => {
                let factor = WHEEL_DELTA / PIXELS_PER_NOTCH;
                let (rx, ry) = &mut self.wheel_rest;
                (take_whole(rx, dx * factor), take_whole(ry, dy * factor))
            }
        };
        let mut out = Vec::new();
        // Same convention as Windows: positive = forward vertically, right horizontally.
        if dy != 0 {
            out.push(WinInput::mouse(0, 0, dy as u32, MOUSEEVENTF_WHEEL));
        }
        if dx != 0 {
            out.push(WinInput::mouse(0, 0, dx as u32, MOUSEEVENTF_HWHEEL));
        }
        out
    }

    fn send(&mut self, inputs: &[WinInput]) -> Result<(), EmulateError> {
        if inputs.is_empty() {
            return Ok(());
        }
        self.sink.send(inputs)
    }
}

/// Adds `delta` to the remainder and extracts the integer part; the fraction is left for next time.
fn take_whole(rest: &mut f64, delta: f64) -> i32 {
    if !delta.is_finite() {
        return 0;
    }
    *rest += delta;
    // The margin avoids losing a unit to rounding (100 × 1.2 adds up to 119.999…).
    let whole = (*rest + rest.signum() * 1e-9).trunc();
    *rest -= whole;
    whole.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

fn checked(desktop: Desktop) -> Result<Desktop, EmulateError> {
    let empty = |r: &Rect| r.width == 0 || r.height == 0;
    if empty(&desktop.virtual_rect) {
        return Err(EmulateError::NoDesktop);
    }
    Ok(Desktop {
        monitors: desktop.monitors.into_iter().filter(|m| !empty(m)).collect(),
        ..desktop
    })
}

fn center(r: &Rect) -> Point {
    Point::new(
        r.left() + f64::from(r.width) / 2.0,
        r.top() + f64::from(r.height) / 2.0,
    )
}

fn px_center((x, y): (i32, i32)) -> Point {
    Point::new(f64::from(x) + 0.5, f64::from(y) + 0.5)
}

/// Keyboard record for a physical key.
pub fn key_input(usage: HidUsage, state: KeyState) -> Result<WinInput, EmulateError> {
    let up = if state == KeyState::Released {
        KEYEVENTF_KEYUP
    } else {
        0
    };
    if usage == HidUsage::key(0x48) {
        return Ok(WinInput::Keyboard {
            vk: VK_PAUSE,
            scan: 0,
            flags: up,
            extra_info: TANDEM_EXTRA_INFO,
        });
    }
    let sc = keymap::to_win(usage).ok_or(EmulateError::UnmappedKey(usage))?;
    let ext = if sc.is_extended() {
        KEYEVENTF_EXTENDEDKEY
    } else {
        0
    };
    Ok(WinInput::key(
        u16::from(sc.code()),
        KEYEVENTF_SCANCODE | ext | up,
    ))
}

/// Mouse record for a button.
pub fn button_input(button: Button, state: KeyState) -> Result<WinInput, EmulateError> {
    let down = state == KeyState::Pressed;
    let pick = |d: u32, u: u32| if down { d } else { u };
    let (flags, data) = match normalize_button(button)? {
        Button::Left => (pick(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP), 0),
        Button::Right => (pick(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP), 0),
        Button::Middle => (pick(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP), 0),
        Button::Back => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), XBUTTON1),
        Button::Forward => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), XBUTTON2),
        Button::Other(n) => return Err(EmulateError::UnsupportedButton(n)),
    };
    Ok(WinInput::mouse(0, 0, data, flags))
}

/// `Other(n)` with a number that Windows does have → its named button.
fn normalize_button(button: Button) -> Result<Button, EmulateError> {
    Ok(match button {
        Button::Other(0) => Button::Left,
        Button::Other(1) => Button::Right,
        Button::Other(2) => Button::Middle,
        Button::Other(3) => Button::Back,
        Button::Other(4) => Button::Forward,
        Button::Other(n) => return Err(EmulateError::UnsupportedButton(n)),
        b => b,
    })
}

#[cfg(test)]
mod tests;
