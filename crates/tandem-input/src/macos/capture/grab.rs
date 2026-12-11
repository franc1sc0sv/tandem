//! Swallowing input and freezing/hiding the cursor, in a balanced way.
//!
//! `CGDisplayHideCursor` keeps a counter: every hide needs its show, or the
//! cursor stays invisible. This guarantees that it is hidden and frozen only once for
//! each time input is taken, and that everything is given back even if the grab is
//! dropped from the tap thread (the event consumer disappeared) or on
//! destroying the capture.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::CaptureError;
use crate::geometry::Point;

/// Extra shows tried when the cursor stays hidden after giving input back (T-375): the
/// counter can carry hides that were never paired (a failed show, another process).
const MAX_EXTRA_SHOWS: u32 = 16;

/// What the grab needs from the system. On macOS `sys` implements it with
/// CoreGraphics; tests use a double.
pub trait CursorBackend: Send {
    /// `true`: the mouse stops moving the cursor (but its deltas keep reaching
    /// the tap). `CGAssociateMouseAndMouseCursorPosition(!frozen)`.
    fn set_frozen(&mut self, frozen: bool) -> Result<(), CaptureError>;
    /// Hide or show the cursor even if Tandem is not the active app.
    fn set_hidden(&mut self, hidden: bool) -> Result<(), CaptureError>;
    /// Put the cursor at `pos` (global coordinates in points).
    fn warp(&mut self, pos: Point) -> Result<(), CaptureError>;
    /// Whether the cursor is drawn (`CGCursorIsVisible`). Where the system cannot tell, `true`.
    fn cursor_visible(&self) -> bool {
        true
    }
    /// Secure Event Input (a password field has focus): the tap does not see
    /// the keyboard, so there is no crossing to the other machine.
    fn secure_input_active(&self) -> bool;
}

struct Inner<C> {
    backend: C,
    /// What is really applied. They go separately so that a failure halfway
    /// does not unbalance the hide counter: what could not be
    /// undone is retried next time.
    frozen: bool,
    hidden: bool,
    /// Hides that failed with an error but may have applied: the only ones that can be unpaired
    /// (the system's counter belongs to this process, so nothing else of ours leaks).
    suspect: u32,
}

/// State of the grab, shared between the capture's owner and the tap thread.
pub struct Grab<C> {
    /// What the tap reads on each event, without blocking.
    grabbed: AtomicBool,
    inner: Mutex<Inner<C>>,
}

impl<C: CursorBackend> Grab<C> {
    pub fn new(backend: C) -> Self {
        Self {
            grabbed: AtomicBool::new(false),
            inner: Mutex::new(Inner {
                backend,
                frozen: false,
                hidden: false,
                suspect: 0,
            }),
        }
    }

    /// Whether the tap has to swallow input.
    pub fn is_grabbed(&self) -> bool {
        self.grabbed.load(Ordering::Acquire)
    }

    /// Takes (`true`) or gives back (`false`) local input. Repeating the same
    /// value does nothing.
    ///
    /// Taking it fails with [`CaptureError::SecureInput`] if a password
    /// field is active. If freezing or hiding fails, what was done is undone and
    /// input stays local.
    pub fn set(&self, grab: bool) -> Result<(), CaptureError> {
        let mut inner = self.lock();
        if grab {
            if self.is_grabbed() {
                return Ok(());
            }
            if inner.backend.secure_input_active() {
                return Err(CaptureError::SecureInput);
            }
            if !inner.frozen {
                inner.backend.set_frozen(true)?;
                inner.frozen = true;
            }
            if !inner.hidden {
                if let Err(e) = inner.backend.set_hidden(true) {
                    inner.suspect += 1;
                    // The most important thing is not to leave the mouse dead.
                    if inner.backend.set_frozen(false).is_ok() {
                        inner.frozen = false;
                    }
                    return Err(e);
                }
                inner.hidden = true;
            }
            self.grabbed.store(true, Ordering::Release);
            tandem_journal::record(
                "input.grab",
                tandem_journal::json!({"grabbed": true, "frozen": inner.frozen, "hidden": inner.hidden}),
            );
            Ok(())
        } else {
            let result = self.give_back(&mut inner);
            tandem_journal::record(
                "input.grab",
                tandem_journal::json!({
                    "grabbed": false, "frozen": inner.frozen, "hidden": inner.hidden,
                    "error": result.as_ref().err().map(ToString::to_string),
                }),
            );
            result
        }
    }

    /// Stops swallowing and shows and unfreezes whatever is still applied. Under the lock.
    fn give_back(&self, inner: &mut Inner<C>) -> Result<(), CaptureError> {
        // First it stops swallowing: even if the rest fails, the Mac gets its
        // keyboard back.
        self.grabbed.store(false, Ordering::Release);
        let mut result = Ok(());
        let was_hidden = inner.hidden;
        if inner.hidden {
            match inner.backend.set_hidden(false) {
                Ok(()) => inner.hidden = false,
                Err(e) => result = Err(e),
            }
        }
        if inner.frozen {
            match inner.backend.set_frozen(false) {
                Ok(()) => inner.frozen = false,
                Err(e) => result = result.and(Err(e)),
            }
        }
        // Only if we had hidden it: a cursor another app hides on purpose is not ours to show.
        if (was_hidden || inner.suspect > 0) && !inner.hidden {
            restore_visibility(inner);
        }
        result
    }

    /// Periodic check by the tap thread (T-375). With local input, what a failed release left
    /// behind is retried and the mouse is associated again. Returns `true` if it had to retry a
    /// release.
    pub fn tick(&self) -> bool {
        let mut inner = self.lock();
        // Checked under the lock: `set(true)` also takes it, so a grab cannot start halfway.
        if self.is_grabbed() {
            return false;
        }
        // `set(false)` could have failed halfway: the state it could not undo is retried.
        let pending = inner.hidden || inner.frozen || inner.suspect > 0;
        if pending {
            let _ = self.give_back(&mut inner);
        }
        // The system's association cannot be read: it is asserted again, it is idempotent.
        // A mouse that stays dissociated freezes the Mac's cursor (T-375).
        let _ = inner.backend.set_frozen(false);
        inner.frozen = false;
        // No sweep of extra shows here: it would fight an app that hides the cursor on purpose
        // (video, games, hide-while-typing) every tick.
        pending
    }

    /// At the start of the agent: the Mac must begin with its mouse associated and the cursor
    /// drawn, whatever a previous run (crashed, killed) left behind.
    pub fn reset(&self) {
        let mut inner = self.lock();
        let _ = inner.backend.set_frozen(false);
        inner.frozen = false;
    }

    /// Gives input back regardless of errors (on destroying the capture, or
    /// when the event consumer no longer exists).
    pub fn release(&self) {
        let _ = self.set(false);
    }

    /// Takes the cursor to `pos`. With local input, it reassociates the mouse:
    /// that way macOS does not ignore movement during the quarter second that follows
    /// a warp.
    pub fn warp(&self, pos: Point) -> Result<(), CaptureError> {
        let mut inner = self.lock();
        inner.backend.warp(pos)?;
        let associated = !self.is_grabbed();
        if associated {
            inner.backend.set_frozen(false)?;
            inner.frozen = false;
        }
        tandem_journal::record(
            "input.cursor.warp",
            tandem_journal::json!({"x": pos.x, "y": pos.y, "associated": associated}),
        );
        Ok(())
    }

    pub fn secure_input_active(&self) -> bool {
        self.lock().backend.secure_input_active()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<C>> {
        // A panic with the lock held does not invalidate the state (they are booleans),
        // and giving the cursor back matters more than propagating the poison.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// While the system says the cursor is not drawn, shows it again (bounded). It
/// catches hides nobody paired: the Mac must never be left with an invisible cursor.
fn restore_visibility<C: CursorBackend>(inner: &mut Inner<C>) -> bool {
    let mut shown = false;
    // At most the hides that may have been left unpaired, never more: an app that hides the
    // cursor on purpose is not ours to show, and our count must not go below zero.
    while inner.suspect > 0 && inner.suspect <= MAX_EXTRA_SHOWS {
        if inner.backend.cursor_visible() {
            break;
        }
        if inner.backend.set_hidden(false).is_err() {
            break;
        }
        inner.suspect -= 1;
        shown = true;
    }
    if inner.backend.cursor_visible() || inner.suspect > MAX_EXTRA_SHOWS {
        inner.suspect = 0;
    }
    if shown {
        tracing::warn!("a hide that failed with an error had applied; shown again");
    }
    shown
}

#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum Call {
        Frozen(bool),
        Hidden(bool),
        Warp(Point),
    }

    /// Test double: records the calls and simulates the
    /// `CGDisplayHideCursor` counter.
    #[derive(Debug, Default)]
    pub struct State {
        pub calls: Vec<Call>,
        pub hide_count: i32,
        pub frozen: bool,
        pub secure_input: bool,
        pub fail_frozen: bool,
        pub fail_hidden: bool,
        /// Hides nobody paired (a failed show that did apply, another process).
        pub leaked_hides: i32,
        /// Simulates a system that cannot tell visibility (`CGCursorIsVisible` always true).
        pub blind: bool,
        /// Another app hides the cursor on purpose: our shows do not change it.
        pub foreign_hide: bool,
        /// A failed hide that did apply (the error came after the counter moved).
        pub hide_applies_on_error: bool,
    }

    #[derive(Debug, Clone, Default)]
    pub struct FakeCursor(pub Arc<Mutex<State>>);

    impl FakeCursor {
        pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
            self.0.lock().unwrap()
        }
    }

    impl CursorBackend for FakeCursor {
        fn set_frozen(&mut self, frozen: bool) -> Result<(), CaptureError> {
            let mut s = self.state();
            s.calls.push(Call::Frozen(frozen));
            if s.fail_frozen {
                return Err(CaptureError::Cursor {
                    op: "CGAssociateMouseAndMouseCursorPosition",
                    code: 1001,
                });
            }
            s.frozen = frozen;
            Ok(())
        }

        fn set_hidden(&mut self, hidden: bool) -> Result<(), CaptureError> {
            let mut s = self.state();
            s.calls.push(Call::Hidden(hidden));
            if s.fail_hidden {
                if hidden && s.hide_applies_on_error {
                    s.hide_count += 1;
                }
                return Err(CaptureError::Cursor {
                    op: "CGDisplayHideCursor",
                    code: 1001,
                });
            }
            if hidden {
                s.hide_count += 1;
            } else if s.leaked_hides > 0 && s.hide_count == 0 {
                s.leaked_hides -= 1;
            } else {
                // The counter can go negative: then the next hide would not hide.
                s.hide_count -= 1;
            }
            Ok(())
        }

        fn cursor_visible(&self) -> bool {
            let s = self.state();
            s.blind || (!s.foreign_hide && s.hide_count <= 0 && s.leaked_hides == 0)
        }

        fn warp(&mut self, pos: Point) -> Result<(), CaptureError> {
            self.state().calls.push(Call::Warp(pos));
            Ok(())
        }

        fn secure_input_active(&self) -> bool {
            self.state().secure_input
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::fake::{Call, FakeCursor};
    use super::*;

    fn grab() -> (Grab<FakeCursor>, FakeCursor) {
        let cursor = FakeCursor::default();
        (Grab::new(cursor.clone()), cursor)
    }

    #[test]
    fn taking_freezes_and_hides_once() {
        let (g, c) = grab();
        assert!(!g.is_grabbed());
        g.set(true).unwrap();
        g.set(true).unwrap();
        assert!(g.is_grabbed());
        {
            let s = c.state();
            assert_eq!(s.calls, vec![Call::Frozen(true), Call::Hidden(true)]);
            assert_eq!(s.hide_count, 1);
            assert!(s.frozen);
        }
        g.set(false).unwrap();
        g.set(false).unwrap();
        assert!(!g.is_grabbed());
        let s = c.state();
        assert_eq!(s.hide_count, 0);
        assert!(!s.frozen);
        assert_eq!(s.calls.len(), 4);
    }

    #[test]
    fn with_secure_input_it_is_not_taken() {
        let (g, c) = grab();
        c.state().secure_input = true;
        assert!(g.secure_input_active());
        assert!(matches!(g.set(true), Err(CaptureError::SecureInput)));
        assert!(!g.is_grabbed());
        assert!(c.state().calls.is_empty());
        // Releasing still works.
        g.set(false).unwrap();
    }

    #[test]
    fn if_hiding_fails_it_is_unfrozen() {
        let (g, c) = grab();
        c.state().fail_hidden = true;
        assert!(g.set(true).is_err());
        assert!(!g.is_grabbed());
        let s = c.state();
        assert!(!s.frozen);
        assert_eq!(s.hide_count, 0);
    }

    /// T-362: a refusal by Secure Event Input and then a release (the server goes back to
    /// client) touch neither the hide counter nor the freeze: the cursor stays visible and free.
    #[test]
    fn a_refused_grab_then_a_release_leaves_the_cursor_visible_and_free() {
        let (g, c) = grab();
        c.state().secure_input = true;
        assert!(matches!(g.set(true), Err(CaptureError::SecureInput)));
        g.set(false).unwrap();
        g.release();
        assert_eq!(c.state().hide_count, 0);
        assert!(!c.state().frozen);
        assert!(c.state().calls.is_empty());
        // After the password field goes away, taking and giving back balances out.
        c.state().secure_input = false;
        g.set(true).unwrap();
        g.set(false).unwrap();
        assert_eq!(c.state().hide_count, 0);
        assert!(!c.state().frozen);
    }

    #[test]
    fn if_freezing_fails_it_is_not_hidden() {
        let (g, c) = grab();
        c.state().fail_frozen = true;
        assert!(g.set(true).is_err());
        assert!(!g.is_grabbed());
        assert_eq!(c.state().calls, vec![Call::Frozen(true)]);
    }

    #[test]
    fn releasing_stops_swallowing_even_if_showing_fails() {
        let (g, c) = grab();
        g.set(true).unwrap();
        c.state().fail_hidden = true;
        assert!(g.set(false).is_err());
        assert!(!g.is_grabbed());
        // It tried to unfreeze all the same.
        assert!(!c.state().frozen);
    }

    #[test]
    fn release_from_another_thread() {
        let (g, c) = grab();
        let g = std::sync::Arc::new(g);
        g.set(true).unwrap();
        let g2 = g.clone();
        std::thread::spawn(move || g2.release()).join().unwrap();
        assert!(!g.is_grabbed());
        assert_eq!(c.state().hide_count, 0);
    }

    #[test]
    fn warp_reassociates_only_with_local_focus() {
        let (g, c) = grab();
        let p = Point::new(100.0, 200.0);
        g.warp(p).unwrap();
        assert_eq!(c.state().calls, vec![Call::Warp(p), Call::Frozen(false)]);
        g.set(true).unwrap();
        c.state().calls.clear();
        g.warp(p).unwrap();
        assert_eq!(c.state().calls, vec![Call::Warp(p)]);
        assert!(c.state().frozen);
    }

    /// T-375: a hide that failed but applied is undone, and only that one.
    #[test]
    fn a_hide_that_failed_but_applied_is_undone() {
        let (g, c) = grab();
        {
            let mut s = c.state();
            s.fail_hidden = true;
            s.hide_applies_on_error = true;
        }
        assert!(g.set(true).is_err());
        assert_eq!(c.state().hide_count, 1, "the failed hide did apply");
        c.state().fail_hidden = false;
        g.tick();
        let s = c.state();
        assert_eq!(s.hide_count, 0);
    }

    /// T-375: a failed show leaves `hidden` set; the periodic tick retries it.
    #[test]
    fn the_tick_retries_a_failed_release() {
        let (g, c) = grab();
        g.set(true).unwrap();
        c.state().fail_hidden = true;
        assert!(g.set(false).is_err());
        assert_eq!(c.state().hide_count, 1);
        c.state().fail_hidden = false;
        assert!(g.tick());
        let s = c.state();
        assert_eq!(s.hide_count, 0);
        assert!(!s.frozen);
    }

    /// T-375: an app that hides the cursor on purpose (video, game) is left alone: the tick
    /// issues no shows, does not warn and never pushes our count below zero.
    #[test]
    fn the_tick_leaves_a_persistent_foreign_hide_alone() {
        let (g, c) = grab();
        c.state().foreign_hide = true;
        for _ in 0..50 {
            assert!(!g.tick());
        }
        let s = c.state();
        assert_eq!(s.hide_count, 0);
        assert!(
            s.calls
                .iter()
                .all(|call| matches!(call, Call::Frozen(false)))
        );
    }

    /// T-375: a grab on top of a foreign hide balances out and never goes below zero.
    #[test]
    fn a_grab_over_a_foreign_hide_keeps_our_count_balanced() {
        let (g, c) = grab();
        c.state().foreign_hide = true;
        for _ in 0..5 {
            g.set(true).unwrap();
            g.set(false).unwrap();
            g.tick();
        }
        assert!(c.state().hide_count >= 0);
    }

    /// T-375: while the grab is on, the cursor is hidden on purpose: the tick leaves it.
    #[test]
    fn the_tick_does_not_touch_a_grab_in_progress() {
        let (g, c) = grab();
        g.set(true).unwrap();
        c.state().calls.clear();
        assert!(!g.tick());
        assert!(c.state().calls.is_empty());
        assert_eq!(c.state().hide_count, 1);
    }

    /// T-375: a system that cannot report visibility never gets extra shows.
    #[test]
    fn without_visibility_information_nothing_extra_is_shown() {
        let (g, c) = grab();
        c.state().blind = true;
        g.set(true).unwrap();
        g.set(false).unwrap();
        assert!(!g.tick());
        assert_eq!(c.state().calls.len(), 5);
    }

    /// T-375: a mouse the system left dissociated is associated again by the tick.
    #[test]
    fn the_tick_reassociates_a_mouse_left_dissociated() {
        let (g, c) = grab();
        c.state().frozen = true; // something outside the grab's bookkeeping froze it
        g.tick();
        assert!(!c.state().frozen);
    }

    /// T-375: the agent starts with the mouse associated and the cursor drawn.
    #[test]
    fn a_reset_at_start_undoes_what_a_dead_run_left() {
        let (g, c) = grab();
        {
            let mut s = c.state();
            s.frozen = true;
        }
        g.reset();
        assert!(!c.state().frozen);
    }

    /// T-375, the 2026-12-11 incident: focus B -> A -> B with each session ending without a
    /// clean release (the peer closed the stream, the link changed) and the system refusing
    /// the first attempts. Whatever the order, the Mac ends with its mouse associated and the
    /// cursor drawn.
    #[test]
    fn epochs_flipping_with_failed_releases_leave_the_mac_usable() {
        let (g, c) = grab();
        // Epoch 3: the focus goes to the PC, the link changes right away.
        g.set(true).unwrap();
        {
            let mut s = c.state();
            s.fail_frozen = true;
            s.fail_hidden = true;
        }
        assert!(g.set(false).is_err());
        assert!(!g.is_grabbed());
        // Epoch 4: back to the Mac, the system still refuses; the tick keeps trying.
        g.tick();
        assert_eq!(c.state().hide_count, 1);
        // Epoch 5: the system works again and the PC takes the focus once more.
        {
            let mut s = c.state();
            s.fail_frozen = false;
            s.fail_hidden = false;
        }
        g.set(true).unwrap();
        // The session ends (the peer closed the control stream).
        g.set(false).unwrap();
        g.tick();
        let s = c.state();
        assert_eq!(s.hide_count, 0);
        assert!(!s.frozen);
        assert!(!g.is_grabbed());
    }

    proptest! {
        /// Any sequence of take/release (with intermediate failures) leaves the
        /// hide counter at 0 or 1, consistent with `is_grabbed`, and releasing at the
        /// end always leaves the cursor visible and free.
        #[test]
        fn the_cursor_stays_balanced(ops in prop::collection::vec((any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()), 0..40)) {
            let (g, c) = grab();
            for (want, secure, fail_frozen, fail_hidden) in ops {
                {
                    let mut s = c.state();
                    s.secure_input = secure;
                    s.fail_frozen = fail_frozen;
                    s.fail_hidden = fail_hidden;
                }
                let _ = g.set(want);
                let s = c.state();
                prop_assert!(s.hide_count == 0 || s.hide_count == 1);
                if g.is_grabbed() {
                    prop_assert_eq!(s.hide_count, 1);
                    prop_assert!(s.frozen);
                }
            }
            {
                let mut s = c.state();
                s.fail_frozen = false;
                s.fail_hidden = false;
            }
            g.release();
            let s = c.state();
            prop_assert!(!g.is_grabbed());
            prop_assert_eq!(s.hide_count, 0);
            prop_assert!(!s.frozen);
        }
    }
}
