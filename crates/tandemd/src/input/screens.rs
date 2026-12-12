//! Each machine's screens as the input engine sees them, how they travel to the other
//! agent ([`ScreenRect`]) and the arrangement that comes from them and the desk (DESIGN §7).
//!
//! Per machine its `[[screens]]` declared in the desk apply; if undeclared, the ones it
//! reads itself (the bounds injection uses). A machine that is off has no screens:
//! the cursor does not cross to it. A monitor that does not show this machine (it shows the
//! other, or it is off, in standby or on an unplugged input) ceases to be a screen of this one
//! (DESIGN §7, T-111, T-349): its screen comes from the desk's `[[cables]]`.

use std::collections::BTreeMap;

use tandem_core::{Config, DisplayKey, Machine, MonitorLink, ScreenSpec, State};
use tandem_input::displays::Display;
use tandem_input::geometry::{
    Arrangement, GeometryError, Layout, LayoutOptions, Rect, Screen, ScreenId,
};
use tandem_proto::ScreenRect;

pub fn to_wire(s: &Screen) -> ScreenRect {
    ScreenRect {
        id: s.id.0.clone(),
        x: s.rect.x,
        y: s.rect.y,
        width: s.rect.width,
        height: s.rect.height,
        // Absurd scales do not arrive: `Layout::compute` rejects them first.
        scale_milli: (s.scale * 1000.0).round().clamp(1.0, f64::from(u32::MAX)) as u32,
    }
}

pub fn from_wire(r: &ScreenRect) -> Screen {
    Screen::new(
        r.id.as_str().into(),
        Rect::new(r.x, r.y, r.width, r.height),
        f64::from(r.scale_milli) / 1000.0,
    )
}

/// A screen declared in the desk.
pub fn from_spec(s: &ScreenSpec) -> Screen {
    Screen::new(
        s.id.as_str().into(),
        Rect::new(s.x, s.y, s.width, s.height),
        s.scale.as_f64(),
    )
}

/// The id the machine's own panel (a MacBook's) always has (T-378). It is not numbered with the
/// others: it comes and goes (the built-in display mode, T-353), and an index that moved every
/// time it did would give its id to an external screen, and a saved `[[cables]]` end to the panel.
pub const BUILTIN_ID: &str = "builtin";

/// The id of each screen the engine reads, in the order of `displays`: `screen-1`, `screen-2`...
/// for the external ones and [`BUILTIN_ID`] for the machine's own panel (saved `[[cables]]` refer
/// to them, and `Desk::migrate_legacy_ids` renames the old `pantalla-N`). The id only has to be
/// unique on its machine, so it does not depend on the side. Empty screens have none.
fn ids(displays: &[Display]) -> Vec<Option<String>> {
    let mut n = 0;
    let mut panel = false;
    displays
        .iter()
        .map(|d| {
            if d.rect.width == 0 || d.rect.height == 0 {
                None
            } else if d.builtin && !panel {
                panel = true;
                Some(BUILTIN_ID.to_owned())
            } else {
                n += 1;
                Some(format!("screen-{n}"))
            }
        })
        .collect()
}

pub fn detected(displays: &[Display]) -> Vec<Screen> {
    ids(displays)
        .into_iter()
        .zip(displays)
        .filter_map(|(id, d)| Some(Screen::new(id?.as_str().into(), d.rect, 1.0)))
        .collect()
}

/// The EDID identity of each screen [`detected`] names, under the same id (T-340): `displays`
/// come in the order of the bounds, each with the identity the system gives, if it gives one.
pub fn detected_keys(displays: &[Display]) -> Vec<(String, DisplayKey)> {
    ids(displays)
        .into_iter()
        .zip(displays)
        .filter_map(|(id, d)| Some((id?, d.key?)))
        .collect()
}

/// One-time migration of the ids saved before the panel had its own (T-378): then the engine
/// numbered every screen by its place in the list, panel included, so with the panel on the
/// 34" could be `screen-3` and today the same number names another monitor. For `me`, each
/// engine id in the `[[cables]]` ends and in the custom order is rewritten to the id its monitor
/// has now, by EDID (`keys`: monitor to identity; `screens`: [`detected_keys`]). One whose
/// monitor is not listed or has no identity is suspect, never left pointing at a guess: the
/// cable end is cleared (it is learned again) and the order entry dropped (the screen then joins
/// its machine). Declared `[[screens]]` are the user's ids and are not touched. `true` if
/// something changed.
pub fn migrate_panel_ids(
    desk: &mut Config,
    me: Machine,
    keys: &BTreeMap<String, DisplayKey>,
    screens: &[(String, DisplayKey)],
) -> bool {
    if desk.screens_of(me).next().is_some() {
        return false;
    }
    let links = tandem_core::link_screens(keys, screens);
    let mut changed = false;
    let mut renamed: BTreeMap<String, String> = BTreeMap::new();
    for cable in &mut desk.cables {
        let monitor = cable.monitor.clone();
        let end = cable.end_mut(me);
        let Some(old) = end
            .screen
            .clone()
            .filter(|s| tandem_core::is_engine_screen(s))
        else {
            continue;
        };
        let new = links.get(&monitor).cloned();
        if let Some(n) = &new {
            renamed.insert(old.clone(), n.clone());
        }
        if new.as_deref() != Some(old.as_str()) {
            end.screen = new;
            changed = true;
        }
    }
    if let Some(arr) = desk.arrangement.as_mut() {
        let before = arr.order.clone();
        arr.order = before
            .iter()
            .filter_map(|r| {
                if r.machine != me || !tandem_core::is_engine_screen(&r.id) {
                    return Some(r.clone());
                }
                renamed
                    .get(&r.id)
                    .map(|id| tandem_core::ScreenRef::new(me, id.clone()))
            })
            .collect();
        changed |= arr.order != before;
    }
    changed
}

/// The derived link of each monitor, by id ([`crate::monitors::MonitorHub::links`]).
pub type Links = BTreeMap<String, MonitorLink>;

/// The screens of `machine` whose monitor does not show it ([`MonitorLink::live_for`]):
/// according to `links` and the screen of each `[[cables]]`. A monitor without a declared screen
/// cannot be removed.
pub fn hidden(desk: &Config, machine: Machine, links: &Links) -> Vec<String> {
    desk.cables
        .iter()
        .filter(|c| links.get(&c.monitor).is_some_and(|l| !l.live_for(machine)))
        .filter_map(|c| c.end(machine).screen.clone())
        .collect()
}

/// The arrangement: this machine's screens (`me`) and the other's, declared in
/// `desk` or, if not, the ones read (`mine` here, `theirs` the ones the other agent sent), without the
/// ones that show the other machine ([`hidden`]), and the desk's side and alignment (D18).
/// Without a declared arrangement, A to the left of B with the whole edge (the usual default
/// value).
pub fn arrangement(
    desk: &Config,
    state: &State,
    me: Machine,
    mine: &[Screen],
    theirs: &[Screen],
    links: &Links,
) -> Arrangement {
    let of = |machine: Machine| -> Vec<Screen> {
        if !state.is_on(machine) {
            return Vec::new();
        }
        let mut screens: Vec<Screen> = desk.screens_of(machine).map(from_spec).collect();
        if screens.is_empty() {
            screens = if machine == me {
                mine.to_vec()
            } else {
                theirs.to_vec()
            };
        }
        let hidden = hidden(desk, machine, links);
        screens.retain(|s| !hidden.contains(&s.id.0));
        screens
    };
    Arrangement {
        a: of(Machine::A),
        b: of(Machine::B),
        a_side: desk
            .arrangement
            .as_ref()
            .map(|a| a.a_side)
            .unwrap_or_default(),
        align: desk.arrangement.as_ref().map(|a| a.align),
        // The custom order names screens by the id each system reports: the same ones as
        // `mine`/`theirs` and the `[[screens]]`, so a re-read finds them in their place.
        order: desk
            .arrangement
            .as_ref()
            .map(|a| {
                a.order
                    .iter()
                    .map(|r| (r.machine, ScreenId(r.id.clone())))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// The arrangement's geometry.
pub fn layout(
    desk: &Config,
    state: &State,
    me: Machine,
    (mine, theirs): (&[Screen], &[Screen]),
    links: &Links,
    opts: LayoutOptions,
) -> Result<Layout, GeometryError> {
    let mut layout = Layout::compute(&arrangement(desk, state, me, mine, theirs, links), opts)?;
    for machine in [Machine::A, Machine::B] {
        let own = if machine == me { mine } else { theirs };
        if shown_elsewhere(desk, state, machine, own, links) {
            layout = layout.with_shown_elsewhere(machine);
        }
    }
    Ok(layout)
}

/// `machine` is on and has screens, and every one of them shows the other machine (or is
/// off): a scene, not screens still unknown. Then the keyboard and mouse go over there.
pub fn shown_elsewhere(
    desk: &Config,
    state: &State,
    machine: Machine,
    read: &[Screen],
    links: &Links,
) -> bool {
    if !state.is_on(machine) {
        return false;
    }
    let declared: Vec<Screen> = desk.screens_of(machine).map(from_spec).collect();
    let screens = if declared.is_empty() { read } else { &declared };
    let hidden = hidden(desk, machine, links);
    !screens.is_empty() && screens.iter().all(|s| hidden.contains(&s.id.0))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tandem_core::{Align, LinkState, Powered, Scale, Side};
    use tandem_input::geometry::{Motion, Point};

    use super::*;

    fn both_on() -> State {
        State {
            on: Powered::both(),
            scene: None,
        }
    }

    fn mon(id: &str, x: i32, w: u32) -> Screen {
        Screen::new(id.into(), Rect::new(x, 0, w, 1440), 1.0)
    }

    fn ext(x: i32, w: u32) -> Display {
        Display::external(Rect::new(x, 0, w, 1440), None)
    }

    fn panel(x: i32) -> Display {
        Display {
            rect: Rect::new(x, 0, 1512, 982),
            key: None,
            builtin: true,
        }
    }

    #[test]
    fn detected_screens_get_one_id_each() {
        let got = detected(&[
            ext(-3440, 3440),
            Display::external(Rect::new(0, 0, 0, 10), None),
            ext(0, 1512),
        ]);
        let ids: Vec<_> = got.iter().map(|s| s.id.0.as_str()).collect();
        assert_eq!(ids, ["screen-1", "screen-2"]);
        assert_eq!(got[0].rect, Rect::new(-3440, 0, 3440, 1440));
        assert_eq!(got[1].scale, 1.0);
    }

    /// T-378: the built-in panel has its own id; the external screens keep theirs whether it is
    /// on or not and wherever the system lists it (a saved `[[cables]]` end cannot move to it).
    #[test]
    fn the_built_in_panel_never_takes_the_id_of_an_external_screen() {
        let ids = |d: &[Display]| -> Vec<(String, i32)> {
            detected(d)
                .into_iter()
                .map(|s| (s.id.0, s.rect.x))
                .collect()
        };
        let off = ids(&[ext(0, 2560), ext(2560, 3440)]);
        let first = ids(&[panel(-1512), ext(0, 2560), ext(2560, 3440)]);
        let last = ids(&[ext(0, 2560), ext(2560, 3440), panel(-1512)]);
        let middle = ids(&[ext(0, 2560), panel(-1512), ext(2560, 3440)]);
        for on in [&first, &last, &middle] {
            let mut externals: Vec<_> = on
                .iter()
                .filter(|(id, _)| id != BUILTIN_ID)
                .cloned()
                .collect();
            externals.sort();
            assert_eq!(externals, {
                let mut o = off.clone();
                o.sort();
                o
            });
            assert!(on.contains(&(BUILTIN_ID.to_owned(), -1512)));
        }
        // With the 34" off the panel still is `builtin`, not the 34"'s `screen-2`.
        assert_eq!(
            ids(&[ext(0, 2560), panel(-1512)]),
            [("screen-1".to_owned(), 0), (BUILTIN_ID.to_owned(), -1512)]
        );
    }

    /// T-378: a panel with the id `builtin` is a screen of its machine in the geometry: the
    /// cursor enters it, and the crossing to the PC is computed with the whole union.
    #[test]
    fn the_built_in_panel_is_part_of_the_macs_geometry() {
        let mac = detected(&[panel(-1512), ext(0, 2560)]);
        let pc = [mon("27", 0, 2560)];
        let l = layout(
            &Config::default(),
            &both_on(),
            Machine::A,
            (&mac, &pc),
            &Links::new(),
            LayoutOptions::default(),
        )
        .unwrap();
        assert_eq!(l.screens(Machine::A).len(), 2);
        assert!(
            l.screens(Machine::A)
                .iter()
                .any(|s| s.id == BUILTIN_ID.into())
        );
    }

    /// T-378: the 34" (`screen-2`, cable end of the Mac) shows the PC and leaves the Mac's
    /// geometry; the panel, listed in its place, keeps its screen and the PC still crosses to it.
    #[test]
    fn a_monitor_hidden_from_the_mac_does_not_take_the_panel_with_it() {
        let mut desk = Config::default();
        let mut cable = tandem_core::MonitorCable::new("m34");
        cable.a.screen = Some("screen-2".into());
        desk.cables.push(cable);
        let links = Links::from([("m34".to_owned(), link(LinkState::ShowsMachine(Machine::B)))]);
        // The 34" is no longer in the system's list while it shows the PC: the panel is second.
        let mac = detected(&[ext(0, 2560), panel(-1512)]);
        let arr = arrangement(&desk, &both_on(), Machine::A, &mac, &[], &links);
        let ids: Vec<_> = arr.a.iter().map(|s| s.id.0.as_str()).collect();
        assert_eq!(ids, ["screen-1", BUILTIN_ID]);
    }

    /// T-378: a config saved while the panel was numbered (`[panel, G5, 34"]`, the 34" as
    /// `screen-3`) points at the right monitors after the panel gets its own id.
    #[test]
    fn a_config_saved_with_the_panel_numbered_is_remapped_by_edid() {
        let key = |p| DisplayKey {
            vendor: 1,
            product: p,
            serial: 0,
        };
        let (g5, m34, other) = (key(5), key(34), key(99));
        let mut desk = Config::default();
        for (monitor, old) in [
            ("g5", "screen-2"),
            ("m34", "screen-3"),
            ("gone", "screen-4"),
        ] {
            let mut c = tandem_core::MonitorCable::new(monitor);
            c.a.screen = Some(old.into());
            desk.cables.push(c);
        }
        let mut named = tandem_core::MonitorCable::new("named");
        named.a.screen = Some("desk-left".into());
        desk.cables.push(named);
        desk.arrangement = Some(tandem_core::Arrangement {
            order: vec![
                tandem_core::ScreenRef::new(Machine::A, "screen-3"),
                tandem_core::ScreenRef::new(Machine::B, "screen-3"),
                tandem_core::ScreenRef::new(Machine::A, "screen-1"),
                tandem_core::ScreenRef::new(Machine::A, "screen-2"),
            ],
            ..Default::default()
        });
        // Today: the panel is `builtin`, the G5 `screen-1`; the 34" is not listed.
        let now = detected_keys(&[
            Display {
                key: Some(other),
                ..panel(-1512)
            },
            Display::external(Rect::new(0, 0, 2560, 1440), Some(g5)),
        ]);
        let keys = BTreeMap::from([
            ("g5".to_owned(), g5),
            ("m34".to_owned(), m34),
            ("named".to_owned(), other),
        ]);
        assert!(migrate_panel_ids(&mut desk, Machine::A, &keys, &now));
        let end = |m: &str| {
            desk.cables
                .iter()
                .find(|c| c.monitor == m)
                .and_then(|c| c.a.screen.clone())
        };
        assert_eq!(end("g5").as_deref(), Some("screen-1"));
        // Not listed: it must not keep a number that now names the G5.
        assert_eq!(end("m34"), None);
        assert_eq!(end("gone"), None);
        assert_eq!(end("named").as_deref(), Some("desk-left"));
        let order: Vec<_> = desk
            .arrangement
            .as_ref()
            .unwrap()
            .order
            .iter()
            .map(|r| (r.machine, r.id.as_str()))
            .collect();
        // The G5's old `screen-2` is now `screen-1`; the unknown ones are dropped; the PC's stay.
        assert_eq!(order, [(Machine::B, "screen-3"), (Machine::A, "screen-1")]);
        // A second pass changes nothing.
        assert!(!migrate_panel_ids(&mut desk, Machine::A, &keys, &now));
    }

    /// T-340: the identity of each screen goes under the same id [`detected`] gives it.
    #[test]
    fn each_screen_key_has_the_id_of_its_screen() {
        let key = |product| DisplayKey {
            vendor: 0x4C2D,
            product,
            serial: 0,
        };
        let displays = [
            ext(0, 1512),
            Display::external(Rect::new(0, 0, 0, 10), Some(key(9))),
            Display::external(Rect::new(1512, 0, 3440, 1440), Some(key(0x7105))),
        ];
        let ids: Vec<_> = detected(&displays).into_iter().map(|s| s.id.0).collect();
        assert_eq!(ids, ["screen-1", "screen-2"]);
        assert_eq!(
            detected_keys(&displays),
            [("screen-2".to_owned(), key(0x7105))]
        );
        let mut with_panel = displays;
        with_panel[0] = Display {
            key: Some(key(1)),
            ..panel(0)
        };
        assert_eq!(
            detected_keys(&with_panel),
            [
                (BUILTIN_ID.to_owned(), key(1)),
                ("screen-1".to_owned(), key(0x7105))
            ]
        );
    }

    #[test]
    fn each_machine_puts_its_screens_on_its_side() {
        let desk = Config::default();
        let m34 = mon("pc-1", 0, 3440);
        let mut state = State::initial(Machine::A);
        state.on.b = true;
        let opts = LayoutOptions::default();
        let none = Links::new();
        let pc = layout(
            &desk,
            &state,
            Machine::B,
            (std::slice::from_ref(&m34), &[]),
            &none,
            opts,
        )
        .unwrap();
        let mac = layout(&desk, &state, Machine::A, (&[], &[m34]), &none, opts).unwrap();
        assert_eq!(pc, mac);
        assert_eq!(pc.screens(Machine::B).len(), 1);
        assert!(pc.screens(Machine::A).is_empty());
    }

    #[test]
    fn a_reread_of_the_displays_does_not_reset_the_custom_order() {
        // The PC to the right of the Mac's 34", which the preset would put after the
        // built-in display (T-369).
        let desk = Config {
            arrangement: Some(tandem_core::Arrangement {
                order: vec![
                    tandem_core::ScreenRef::new(Machine::A, "laptop"),
                    tandem_core::ScreenRef::new(Machine::A, "34"),
                    tandem_core::ScreenRef::new(Machine::B, "27"),
                ],
                ..Default::default()
            }),
            ..Config::default()
        };
        let pc = [mon("27", 0, 2560)];
        let read = |mac: &[Screen]| {
            layout(
                &desk,
                &both_on(),
                Machine::A,
                (mac, &pc),
                &Links::new(),
                LayoutOptions::default(),
            )
            .unwrap()
        };
        let cross = |l: &Layout| l.step(Machine::B, Point::new(10.0, 700.0), -30.0, 0.0);
        let first = read(&[mon("34", 0, 3440), mon("laptop", -1512, 1512)]);
        let Motion::Cross { pos, .. } = cross(&first) else {
            panic!("the PC does not cross");
        };
        assert_eq!(pos.x, 3439.0, "into the 34\"'s right edge");
        // The system lists them in another order and the 34" goes away and comes back: the
        // crossing stays where the user put it.
        let without = read(&[mon("laptop", -1512, 1512)]);
        assert!(matches!(cross(&without), Motion::Cross { pos, .. } if pos.x == -1.0));
        let again = read(&[mon("laptop", -1512, 1512), mon("34", 0, 3440)]);
        assert_eq!(cross(&again), cross(&first));
        assert_eq!(
            desk.arrangement.as_ref().map(|a| a.order.len()),
            Some(3),
            "nothing rewrites the order"
        );
    }

    #[test]
    fn declared_screens_replace_the_detected_ones_and_set_the_side() {
        let mut desk = Config {
            screens: vec![ScreenSpec {
                machine: Machine::B,
                id: "34".into(),
                x: 0,
                y: 0,
                width: 3440,
                height: 1440,
                scale: Scale::from_milli(1250),
            }],
            ..Config::default()
        };
        desk.arrangement = Some(tandem_core::Arrangement {
            a_side: Side::Right,
            align: Align::End,
            ..Default::default()
        });
        let mine = [mon("mac-1", 0, 1512)];
        let theirs = [mon("pc-1", 0, 1920)];
        let arr = arrangement(&desk, &both_on(), Machine::A, &mine, &theirs, &Links::new());
        assert_eq!(arr.a, mine);
        assert_eq!(arr.b.len(), 1);
        assert_eq!(arr.b[0].id, "34".into());
        assert_eq!(arr.b[0].scale, 1.25);
        assert_eq!((arr.a_side, arr.align), (Side::Right, Some(Align::End)));
        // Undeclared, the Mac goes to the left, without alignment, and the ones read apply.
        let arr = arrangement(
            &Config::default(),
            &both_on(),
            Machine::A,
            &mine,
            &theirs,
            &Links::new(),
        );
        assert_eq!((arr.a, arr.b), (mine.to_vec(), theirs.to_vec()));
        assert_eq!((arr.a_side, arr.align), (Side::Left, None));
    }

    #[test]
    fn a_machine_that_is_off_has_no_screens() {
        let mine = [mon("mac-1", 0, 1512)];
        let theirs = [mon("pc-1", 0, 1920)];
        let arr = arrangement(
            &Config::default(),
            &State::initial(Machine::A),
            Machine::A,
            &mine,
            &theirs,
            &Links::new(),
        );
        assert!(arr.b.is_empty());
        assert_eq!(arr.a, mine);
    }

    /// T-111: the 34" shows the Mac (A) -> it ceases to be a screen of the PC (B), which is left
    /// without screens; back to the PC -> it leaves the Mac. Without a declared screen nothing is touched.
    #[test]
    fn a_monitor_showing_the_other_machine_leaves_the_geometry() {
        let mut desk = Config::default();
        let mut cable = tandem_core::MonitorCable::new("m34");
        cable.a.screen = Some("mac-2".into());
        cable.b.screen = Some("pc-1".into());
        desk.cables.push(cable);
        let mine = [mon("mac-1", 0, 1512), mon("mac-2", 1512, 3440)];
        let theirs = [mon("pc-1", 0, 3440)];
        let shows =
            |m: Machine| Links::from([("m34".to_owned(), link(LinkState::ShowsMachine(m)))]);
        let arr = arrangement(
            &desk,
            &both_on(),
            Machine::A,
            &mine,
            &theirs,
            &shows(Machine::A),
        );
        assert_eq!(arr.a, mine);
        assert!(arr.b.is_empty(), "the PC has nowhere to show the cursor");
        let arr = arrangement(
            &desk,
            &both_on(),
            Machine::A,
            &mine,
            &theirs,
            &shows(Machine::B),
        );
        assert_eq!(arr.a, mine[..1]);
        assert_eq!(arr.b, theirs);
        // Without knowing what it shows, or without a declared screen, all remain.
        let arr = arrangement(&desk, &both_on(), Machine::A, &mine, &theirs, &Links::new());
        assert_eq!((arr.a.len(), arr.b.len()), (2, 1));
        desk.cables[0].a.screen = None;
        let arr = arrangement(
            &desk,
            &both_on(),
            Machine::A,
            &mine,
            &theirs,
            &shows(Machine::B),
        );
        assert_eq!(arr.a, mine);
    }

    /// Scene "only Mac": the PC has screens, but all show the Mac. That (and not screens still
    /// unknown, or a machine that is off) is what sends the cursor to the Mac by itself.
    #[test]
    fn a_machine_whose_every_screen_shows_the_other_is_marked() {
        let mut desk = Config::default();
        let mut cable = tandem_core::MonitorCable::new("m34");
        cable.a.screen = Some("mac-1".into());
        cable.b.screen = Some("pc-1".into());
        desk.cables.push(cable);
        let mac = [mon("mac-1", 0, 3440)];
        let pc = [mon("pc-1", 0, 3440)];
        let shows =
            |m: Machine| Links::from([("m34".to_owned(), link(LinkState::ShowsMachine(m)))]);
        let opts = LayoutOptions::default();
        let l = layout(
            &desk,
            &both_on(),
            Machine::B,
            (&pc, &mac),
            &shows(Machine::A),
            opts,
        )
        .unwrap();
        assert!(l.shown_elsewhere(Machine::B));
        assert!(!l.shown_elsewhere(Machine::A));
        // The same seen from the Mac.
        let l = layout(
            &desk,
            &both_on(),
            Machine::A,
            (&mac, &pc),
            &shows(Machine::A),
            opts,
        )
        .unwrap();
        assert!(l.shown_elsewhere(Machine::B));
        // Back to the PC, or without knowing what it shows: not marked.
        let l = layout(
            &desk,
            &both_on(),
            Machine::B,
            (&pc, &mac),
            &shows(Machine::B),
            opts,
        )
        .unwrap();
        assert!(!l.shown_elsewhere(Machine::B));
        let l = layout(
            &desk,
            &both_on(),
            Machine::B,
            (&pc, &mac),
            &Links::new(),
            opts,
        )
        .unwrap();
        assert!(!l.shown_elsewhere(Machine::B));
        // The PC's screens not read yet: no screens, but it is not a scene.
        let l = layout(
            &desk,
            &both_on(),
            Machine::B,
            (&[], &mac),
            &shows(Machine::A),
            opts,
        )
        .unwrap();
        assert!(l.screens(Machine::B).is_empty());
        assert!(!l.shown_elsewhere(Machine::B));
        // Off: it is not marked either.
        let off = State::initial(Machine::A);
        assert!(!shown_elsewhere(
            &desk,
            &off,
            Machine::B,
            &pc,
            &shows(Machine::A)
        ));
    }

    fn link(state: LinkState) -> MonitorLink {
        MonitorLink {
            state,
            ..MonitorLink::default()
        }
    }

    /// T-349: a monitor that goes to standby or off leaves the geometry of both machines; one
    /// whose state is unknown stays.
    #[test]
    fn a_monitor_in_standby_or_off_leaves_the_geometry() {
        let mut desk = Config::default();
        let mut cable = tandem_core::MonitorCable::new("m34");
        cable.a.screen = Some("mac-2".into());
        cable.b.screen = Some("pc-1".into());
        desk.cables.push(cable);
        let mine = [mon("mac-1", 0, 1512), mon("mac-2", 1512, 3440)];
        let theirs = [mon("pc-1", 0, 3440), mon("pc-2", 3440, 1920)];
        for state in [
            LinkState::Standby,
            LinkState::Off,
            LinkState::ActiveInputUnplugged(Machine::A),
        ] {
            let links = Links::from([("m34".to_owned(), link(state))]);
            let arr = arrangement(&desk, &both_on(), Machine::A, &mine, &theirs, &links);
            assert_eq!(arr.a, mine[..1], "{state:?}");
            assert_eq!(arr.b, theirs[1..], "{state:?}");
        }
        let links = Links::from([("m34".to_owned(), link(LinkState::Unknown))]);
        let arr = arrangement(&desk, &both_on(), Machine::A, &mine, &theirs, &links);
        assert_eq!((arr.a.len(), arr.b.len()), (2, 2));
    }

    proptest! {
        /// What travels comes back the same (with the scale in thousandths).
        #[test]
        fn wire_round_trip(
            x in any::<i32>(), y in any::<i32>(),
            w in 1u32.., h in 1u32..,
            milli in 1u32..10_000,
            id in "[a-z0-9-]{0,10}",
        ) {
            let r = ScreenRect { id, x, y, width: w, height: h, scale_milli: milli };
            prop_assert_eq!(to_wire(&from_wire(&r)), r);
        }
    }
}
