//! The local cursor off a screen nobody sees (T-370): Win+Shift+Arrow, a program that warps it
//! or the physical mouse can leave the Windows cursor on the screen of a monitor that shows the
//! other machine. It goes to the nearest point of a screen somebody sees, unless the input
//! engine has the focus on the other machine (then the cursor here is the engine's).

use std::sync::{Arc, Mutex, PoisonError};

use super::RescueScreen;

/// Reading and moving this machine's cursor.
pub trait CursorMover: Send + Sync + std::fmt::Debug {
    fn position(&self) -> Option<(i32, i32)>;
    fn move_to(&self, x: i32, y: i32) -> Result<(), String>;
}

/// The real one of this system: Win32 on Windows, none elsewhere (macOS turns the display off).
pub fn system_cursor_mover() -> Option<Arc<dyn CursorMover>> {
    #[cfg(windows)]
    {
        Some(Arc::new(crate::windows::rescue::Win32Cursor))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn contains(s: &RescueScreen, (x, y): (i32, i32)) -> bool {
    let r = &s.rect;
    i64::from(x) >= i64::from(r.x)
        && i64::from(x) < i64::from(r.x) + i64::from(r.width)
        && i64::from(y) >= i64::from(r.y)
        && i64::from(y) < i64::from(r.y) + i64::from(r.height)
}

/// Where a cursor at `pos` has to go: `None` when it is on a screen somebody sees, on none of
/// the hidden ones, or when nothing is seen. `screens` are the rescue's
/// ([`super::WindowRescue::screens_seen`]).
pub fn cursor_target(pos: (i32, i32), screens: &[(RescueScreen, bool)]) -> Option<(i32, i32)> {
    if screens
        .iter()
        .any(|(s, hidden)| !hidden && contains(s, pos))
    {
        return None;
    }
    if !screens
        .iter()
        .any(|(s, hidden)| *hidden && contains(s, pos))
    {
        return None;
    }
    screens
        .iter()
        .filter(|(s, hidden)| !hidden && s.rect.width > 0 && s.rect.height > 0)
        .map(|(s, _)| {
            let r = &s.rect;
            let right = i64::from(r.x) + i64::from(r.width) - 1;
            let bottom = i64::from(r.y) + i64::from(r.height) - 1;
            let x = i64::from(pos.0).clamp(i64::from(r.x), right);
            let y = i64::from(pos.1).clamp(i64::from(r.y), bottom);
            let d = (x - i64::from(pos.0)).pow(2) + (y - i64::from(pos.1)).pow(2);
            // The primary wins a tie.
            ((d, !s.primary), (x as i32, y as i32))
        })
        .min_by_key(|(k, _)| *k)
        .map(|(_, p)| p)
}

/// One check: the cursor leaves a hidden screen if the focus is here (`focus_here`). Returns
/// where it went.
pub fn keep_cursor(
    mover: &dyn CursorMover,
    screens: &[(RescueScreen, bool)],
    focus_here: bool,
) -> Option<(i32, i32)> {
    if !focus_here {
        return None;
    }
    let to = cursor_target(mover.position()?, screens)?;
    match mover.move_to(to.0, to.1) {
        Ok(()) => Some(to),
        Err(e) => {
            tracing::debug!("the cursor stays on a hidden screen: {e}");
            None
        }
    }
}

/// A test double: a cursor that records where it is put.
#[derive(Debug, Default)]
pub struct FakeCursor {
    inner: Mutex<FakeCursorState>,
}

#[derive(Debug, Default)]
struct FakeCursorState {
    pos: Option<(i32, i32)>,
    moves: Vec<(i32, i32)>,
}

impl FakeCursor {
    pub fn at(x: i32, y: i32) -> Self {
        FakeCursor {
            inner: Mutex::new(FakeCursorState {
                pos: Some((x, y)),
                moves: Vec::new(),
            }),
        }
    }

    pub fn moves(&self) -> Vec<(i32, i32)> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .moves
            .clone()
    }
}

impl CursorMover for FakeCursor {
    fn position(&self) -> Option<(i32, i32)> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pos
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), String> {
        let mut s = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        s.pos = Some((x, y));
        s.moves.push((x, y));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tandem_core::DisplayKey;

    use super::*;
    use crate::geometry::Rect;

    fn screens() -> Vec<(RescueScreen, bool)> {
        let key = DisplayKey {
            vendor: 1,
            product: 1,
            serial: 1,
        };
        vec![
            (
                RescueScreen {
                    rect: Rect::new(-2560, 0, 2560, 1440),
                    work: Rect::new(-2560, 0, 2560, 1400),
                    key: None,
                    primary: false,
                },
                false,
            ),
            (
                RescueScreen {
                    rect: Rect::new(0, 0, 3440, 1440),
                    work: Rect::new(0, 0, 3440, 1400),
                    key: Some(key),
                    primary: true,
                },
                true,
            ),
        ]
    }

    #[test]
    fn a_cursor_on_a_hidden_screen_goes_to_the_nearest_visible_point() {
        let c = FakeCursor::at(1000, 700);
        assert_eq!(keep_cursor(&c, &screens(), true), Some((-1, 700)));
        assert_eq!(c.position(), Some((-1, 700)));
    }

    #[test]
    fn not_while_the_focus_is_on_the_other_machine() {
        let c = FakeCursor::at(1000, 700);
        assert_eq!(keep_cursor(&c, &screens(), false), None);
        assert!(c.moves().is_empty());
    }

    #[test]
    fn a_cursor_on_a_visible_screen_or_with_nothing_hidden_stays() {
        let c = FakeCursor::at(-500, 100);
        assert_eq!(keep_cursor(&c, &screens(), true), None);
        let c = FakeCursor::at(1000, 700);
        assert_eq!(keep_cursor(&c, &[], true), None);
        let mut all = screens();
        all[0].1 = true;
        assert_eq!(keep_cursor(&c, &all, true), None, "nothing is seen");
        assert!(c.moves().is_empty());
    }

    proptest! {
        /// Wherever it was on the hidden screen, it ends on the visible one.
        #[test]
        fn the_target_is_always_on_a_visible_screen(x in 0i32..3440, y in 0i32..1440) {
            let s = screens();
            let to = cursor_target((x, y), &s).unwrap();
            prop_assert!(contains(&s[0].0, to));
        }
    }
}
