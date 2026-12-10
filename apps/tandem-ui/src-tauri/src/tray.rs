//! The menu bar (macOS) and the tray (Windows): what the icon menu shows and where
//! the mini scene opens. The former modes no longer exist: scenes replace them
//! (D6), which the menu does not offer yet.
//!
//! Everything is pure over the [`Snapshot`] to test it without Tauri; `app` only draws it.

use crate::session::{CapsView, ConnectionView, LinkView, PeerView, Snapshot};

/// What the icon menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuView {
    /// Text when hovering the mouse over the icon.
    pub tooltip: String,
    /// Status line, disabled, at the top of the menu.
    pub status: String,
}

impl MenuView {
    pub fn of(snapshot: &Snapshot) -> Self {
        match snapshot {
            Snapshot::Connected {
                agent,
                state,
                peer,
                caps,
                desk,
                ..
            } => {
                // This machine is on (it is the one showing the menu): how the other one
                // is is told, whichever it is (DESIGN §3.7), with its name: the one it announced
                // or the desk's (T-097).
                let other = agent.other();
                let name = caps
                    .peer
                    .as_ref()
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| desk.machines.name(other));
                let power = if state.is_on(other) {
                    format!("{name} on")
                } else {
                    format!("{name} off")
                };
                let mut status = power.clone();
                let mut tooltip = format!("Tandem · {power}");
                match peer {
                    PeerView::Unpaired => status.push_str(" · no paired peer"),
                    // The same status as the window (T-371): a blip is held by the agent, and
                    // only a real loss reads as disconnected.
                    PeerView::Paired { connection, .. } if state.is_on(other) => {
                        if let Some(link) = link_words(connection) {
                            status.push_str(" · ");
                            status.push_str(&link);
                            tooltip.push_str(" · ");
                            tooltip.push_str(&link);
                        }
                    }
                    PeerView::Paired { .. } => {}
                }
                if no_elevated_input(caps) {
                    status.push_str(&format!(" · {NO_ELEVATED_INPUT_SHORT}"));
                    tooltip.push_str(&format!(" · {NO_ELEVATED_INPUT_SHORT}"));
                }
                MenuView { tooltip, status }
            }
            Snapshot::Connecting => MenuView {
                tooltip: "Tandem · connecting…".into(),
                status: "Connecting to tandemd…".into(),
            },
            Snapshot::Unavailable { .. } => MenuView {
                tooltip: "Tandem · no agent".into(),
                status: "No agent".into(),
            },
        }
    }
}

/// How the menu words the link with the other machine; `None` if there is nothing to add.
fn link_words(c: &ConnectionView) -> Option<String> {
    let name = |l: &LinkView| match l {
        LinkView::Usb4 => "USB4",
        LinkView::Ethernet => "Ethernet",
        LinkView::Wifi => "Wi-Fi",
    };
    match c {
        ConnectionView::Connected { link } | ConnectionView::Degraded { link, .. } => {
            Some(name(link).to_string())
        }
        ConnectionView::Reconnecting => Some("reconnecting…".into()),
        ConnectionView::Disconnected { .. } => Some("disconnected".into()),
    }
}

/// What the tray says when elevated windows get no input on this machine (T-372); the module's
/// reason on the Machine page says why and what to do.
pub const NO_ELEVATED_INPUT_SHORT: &str = "no input over admin windows";

/// This machine's protected screens module says elevated windows get no input.
fn no_elevated_input(caps: &CapsView) -> bool {
    caps.here.modules.iter().any(|m| {
        m.id == "secure_desktop"
            && m.reason
                .as_deref()
                .is_some_and(|r| r.contains(tandem_proto::NO_ELEVATED_INPUT))
    })
}

/// A rectangle in physical desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Gap between the mini scene and the bar (or the screen edge).
pub const POPOVER_GAP: f64 = 8.0;

/// Where to open the mini scene (`w`×`h`) after a click at `click`, within the usable area of
/// the screen (without the menu bar or the taskbar).
///
/// Centered under the icon if the bar is at the top (macOS) and above if it is at the bottom (the
/// Windows tray); never outside the usable area.
pub fn popover_origin(click: (f64, f64), w: f64, h: f64, work: Area) -> (f64, f64) {
    let (cx, cy) = click;
    let clamp = |v: f64, lo: f64, hi: f64| v.max(lo).min(hi.max(lo));
    let x = clamp(
        cx - w / 2.0,
        work.x + POPOVER_GAP,
        work.x + work.w - w - POPOVER_GAP,
    );
    let top_half = cy < work.y + work.h / 2.0;
    let y = if top_half {
        work.y + POPOVER_GAP
    } else {
        work.y + work.h - h - POPOVER_GAP
    };
    (x, clamp(y, work.y, work.y + work.h - h))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tandem_core::{Config, Machine, State};
    use tandem_proto::InputStatus;

    use super::*;
    use crate::session::PairingView;

    use Machine::{A, B};

    fn paired() -> PeerView {
        over(ConnectionView::Reconnecting)
    }

    fn over(connection: ConnectionView) -> PeerView {
        PeerView::Paired {
            name: "PC".into(),
            link: None,
            connection,
        }
    }

    /// The test desk: A is called "Mac" and B "PC".
    fn desk() -> Config {
        let mut d = Config::default();
        d.machines.a = Some(tandem_core::MachineInfo::new(
            A,
            tandem_core::Os::MacOs,
            None,
        ));
        d.machines.b = Some(tandem_core::MachineInfo::new(
            B,
            tandem_core::Os::Windows,
            None,
        ));
        d
    }

    fn connected(agent: Machine, state: State, peer: PeerView) -> Snapshot {
        Snapshot::Connected {
            agent,
            desk: desk(),
            state,
            peer,
            pairing: PairingView::Idle,
            input: InputStatus::new(agent).into(),
            caps: crate::session::test_caps(agent),
            monitors: vec![],
        }
    }

    #[test]
    fn the_menu_says_how_the_other_machine_is() {
        let mut on = State::initial(A);
        on.on.b = true;
        let v = MenuView::of(&connected(A, on.clone(), paired()));
        assert_eq!(v.tooltip, "Tandem · PC on · reconnecting…");
        assert_eq!(v.status, "PC on · reconnecting…");
        let usb = ConnectionView::Connected {
            link: LinkView::Usb4,
        };
        let v = MenuView::of(&connected(A, on.clone(), over(usb)));
        assert_eq!(v.status, "PC on · USB4");
        // A held blip reads like the path it holds, never as disconnected (T-371).
        let held = ConnectionView::Degraded {
            link: LinkView::Usb4,
            why: "unstable",
        };
        assert_eq!(
            MenuView::of(&connected(A, on.clone(), over(held))).status,
            "PC on · USB4"
        );
        let lost = ConnectionView::Disconnected {
            why: "no_path",
            secs: Some(12),
            reason: None,
        };
        assert_eq!(
            MenuView::of(&connected(A, on, over(lost))).status,
            "PC on · disconnected"
        );

        let off = MenuView::of(&connected(A, State::initial(A), paired()));
        assert_eq!(off.status, "PC off");

        // Without a peer, the menu says so: the PC is not going to respond.
        let alone = MenuView::of(&connected(A, State::initial(A), PeerView::Unpaired));
        assert_eq!(alone.status, "PC off · no paired peer");

        // On the PC: the one that is said to be off is the Mac, never the PC itself.
        let on_pc = MenuView::of(&connected(B, State::initial(B), paired()));
        assert_eq!(on_pc.status, "Mac off");
        // With nothing saved about the other, "machine A", never an invented "Mac".
        let mut bare = connected(B, State::initial(B), paired());
        if let Snapshot::Connected { desk, .. } = &mut bare {
            *desk = Config::default();
        }
        assert_eq!(MenuView::of(&bare).status, "machine A off");
    }

    fn secure_reason(snapshot: &mut Snapshot, reason: Option<&str>) {
        let Snapshot::Connected { caps, .. } = snapshot else {
            panic!("not connected");
        };
        caps.here.modules.retain(|m| m.id != "secure_desktop");
        caps.here.modules.push(crate::session::ModuleView {
            id: "secure_desktop",
            name: "Protected screens".into(),
            detail: String::new(),
            state: crate::session::ModuleStateView::Unavailable,
            reason: reason.map(str::to_owned),
            switchable: false,
        });
    }

    /// T-372: elevated windows without input used to fail silently.
    #[test]
    fn the_pc_menu_warns_only_when_elevated_windows_get_no_input() {
        let mut s = connected(B, State::initial(B), paired());
        secure_reason(
            &mut s,
            Some(&format!(
                "{}: install it again",
                tandem_proto::NO_ELEVATED_INPUT
            )),
        );
        let v = MenuView::of(&s);
        assert!(v.status.ends_with(NO_ELEVATED_INPUT_SHORT), "{}", v.status);
        assert!(
            v.tooltip.ends_with(NO_ELEVATED_INPUT_SHORT),
            "{}",
            v.tooltip
        );
        // Through the user pipe: only the secure desktop is missing, no warning.
        secure_reason(
            &mut s,
            Some("Elevated windows get the keyboard and mouse; ..."),
        );
        assert_eq!(MenuView::of(&s).status, "Mac off");
        secure_reason(&mut s, None);
        assert_eq!(MenuView::of(&s).status, "Mac off");
        // The Mac has no such module.
        let mac = MenuView::of(&connected(A, State::initial(A), paired()));
        assert!(!mac.status.contains(NO_ELEVATED_INPUT_SHORT));
    }

    #[test]
    fn the_menu_without_agent_says_so() {
        assert_eq!(
            MenuView::of(&Snapshot::Connecting).status,
            "Connecting to tandemd…"
        );
        let v = MenuView::of(&Snapshot::Unavailable {
            endpoint: None,
            reason: "x".into(),
        });
        assert_eq!(v.status, "No agent");
    }

    const SCREEN: Area = Area {
        x: 0.0,
        y: 50.0,
        w: 2000.0,
        h: 1000.0,
    };

    #[test]
    fn opens_under_a_menu_bar_icon() {
        // macOS: icon at the top right; the usable area starts under the bar.
        let (x, y) = popover_origin((1500.0, 20.0), 400.0, 300.0, SCREEN);
        assert_eq!((x, y), (1300.0, 50.0 + POPOVER_GAP));
    }

    #[test]
    fn opens_above_a_tray_icon() {
        // Windows: tray at the bottom right, flush with the edge.
        let (x, y) = popover_origin((1990.0, 1070.0), 400.0, 300.0, SCREEN);
        assert_eq!(x, 2000.0 - 400.0 - POPOVER_GAP);
        assert_eq!(y, 50.0 + 1000.0 - 300.0 - POPOVER_GAP);
    }

    proptest! {
        /// Wherever the click is, the mini scene stays entirely inside the usable area.
        #[test]
        fn always_inside_the_work_area(
            cx in -500.0f64..3000.0,
            cy in -500.0f64..2000.0,
            w in 100.0f64..600.0,
            h in 100.0f64..600.0,
        ) {
            let (x, y) = popover_origin((cx, cy), w, h, SCREEN);
            prop_assert!(x >= SCREEN.x && x + w <= SCREEN.x + SCREEN.w);
            prop_assert!(y >= SCREEN.y && y + h <= SCREEN.y + SCREEN.h);
        }
    }
}
