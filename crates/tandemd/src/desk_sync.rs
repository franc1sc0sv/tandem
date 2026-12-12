//! The desk shared between the two machines (T-084, T-099).
//!
//! The desk ([`tandem_core::Desk`]: machines, arrangement, scenes, shortcuts, preferences and
//! modules) belongs to both, not to one machine: a change made on either holds for
//! both. Each agent keeps its copy in `tandem.toml` with its stamp (`desk_rev`, `desk_at`,
//! `desk_origin`) and sends it to the other on connecting and with each change
//! ([`tandem_proto::ControlMsg::Desk`]). The last one wins ([`tandem_core::DeskVersion`]).
//!
//! A hand-edited `tandem.toml` does not match the fingerprint the agent wrote
//! ([`fingerprint`]): on start it counts as a change by this machine.
//!
//! What is local-only (machine, identity, network, ports, paths, power) never travels.

use tandem_core::Desk;

/// Stable fingerprint of the desk (64-bit FNV-1a over its JSON), in hexadecimal: it does not depend
/// on the Rust version or the agent's, so it does not change on its own between starts.
pub fn fingerprint(desk: &Desk) -> String {
    // Serializing these types to JSON does not fail: the maps have text keys.
    let mut json = serde_json::to_vec(desk).unwrap_or_default();
    // A section added later counts only once it is used: a file written by an earlier version keeps
    // its fingerprint and is not taken for a hand edit after an update. `builtin_display` is the
    // last field of the desk (T-353).
    let unused = br#","builtin_display":{"a":null,"b":null}}"#;
    if json.ends_with(unused) {
        json.truncate(json.len() - unused.len());
        json.push(b'}');
    }
    // Likewise `share_input` (T-380): while sharing is on (the default) the fingerprint is the one
    // earlier versions wrote. A string inside the JSON cannot contain this text: its quotes
    // would be escaped.
    let shared = br#","share_input":true"#;
    if let Some(at) = json.windows(shared.len()).position(|w| w == shared) {
        json.drain(at..at + shared.len());
    }
    // And a scene's `input_sharing` (T-381) while it follows the desk, which is how all of them
    // were written before.
    let follows = br#","input_sharing":"desk""#;
    while let Some(at) = json.windows(follows.len()).position(|w| w == follows) {
        json.drain(at..at + follows.len());
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in json {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Whether the `tandem.toml` desk was changed by hand since the agent wrote it.
/// Without a fingerprint (a generated file or one from an earlier version), only if it is not the
/// factory one.
pub fn edited_by_hand(desk: &Desk, sum: Option<&str>) -> bool {
    match sum {
        Some(sum) => fingerprint(desk) != sum,
        None => *desk != Desk::default(),
    }
}

#[cfg(test)]
mod tests {
    use tandem_core::{Machine, Scale, ScreenSpec};

    use super::*;

    fn desk(ids: &[&str]) -> Desk {
        Desk {
            screens: ids
                .iter()
                .map(|id| ScreenSpec {
                    machine: Machine::B,
                    id: (*id).to_owned(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: Scale::ONE,
                })
                .collect(),
            ..Desk::default()
        }
    }

    /// The fingerprint of a desk that does not use `[builtin_display]` is the one earlier versions
    /// wrote (computed here as they did, without the field).
    #[test]
    fn an_unused_builtin_display_keeps_the_old_fingerprint() {
        let d = desk(&["34"]);
        let mut json = serde_json::to_vec(&d).unwrap();
        // The fingerprint also leaves out `share_input` while it is on (T-380).
        let text = String::from_utf8(json)
            .unwrap()
            .replace(r#","share_input":true"#, "");
        json = text.into_bytes();
        let cut = json.len() - br#","builtin_display":{"a":null,"b":null}}"#.len();
        json.truncate(cut);
        json.push(b'}');
        let back: Desk = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, d, "what is hashed is the desk without the field");
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in json {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!(fingerprint(&d), format!("{h:016x}"));
        let mut used = d.clone();
        used.builtin_display
            .set(Machine::B, tandem_core::BuiltinMode::Extended);
        assert_ne!(fingerprint(&used), fingerprint(&d));
    }

    /// A scene that follows the desk (the default) leaves the fingerprint of earlier versions;
    /// one that says otherwise changes it (T-381).
    #[test]
    fn a_scene_following_the_desk_keeps_the_old_fingerprint() {
        let mut d = desk(&["34"]);
        d.scenes = vec![tandem_core::Scene::new("x", "X")];
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.contains(r#","input_sharing":"desk""#));
        let unused = r#","builtin_display":{"a":null,"b":null}}"#;
        let old = json
            .replace(r#","input_sharing":"desk""#, "")
            .replace(r#","share_input":true"#, "");
        // Only the desk's own, at the very end, was left out before; a scene's stays.
        let old = format!("{}}}", old.strip_suffix(unused).unwrap());
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in old.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!(fingerprint(&d), format!("{h:016x}"));
        d.scenes[0].input_sharing = tandem_core::SceneSharing::Stop;
        assert_ne!(fingerprint(&d), format!("{h:016x}"));
    }

    /// Sharing on is the default and leaves the fingerprint of earlier versions; turning it off
    /// changes it (T-380).
    #[test]
    fn sharing_on_keeps_the_old_fingerprint_and_off_changes_it() {
        let d = desk(&["34"]);
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.contains(r#","share_input":true"#));
        let json = json.replace(r#","share_input":true"#, "");
        let old = json.replace(r#","builtin_display":{"a":null,"b":null}}"#, "}");
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in old.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!(fingerprint(&d), format!("{h:016x}"));
        let mut off = d.clone();
        off.prefs.share_input = false;
        assert_ne!(fingerprint(&off), fingerprint(&d));
    }

    #[test]
    fn a_hand_edit_is_noticed_by_the_fingerprint() {
        let d = desk(&["a"]);
        let sum = fingerprint(&d);
        assert_eq!(sum.len(), 16);
        assert!(!edited_by_hand(&d, Some(&sum)));
        assert!(edited_by_hand(&desk(&["b"]), Some(&sum)));
        let mut lock = d.clone();
        lock.shortcuts.lock.clear();
        assert!(edited_by_hand(&lock, Some(&sum)));
        // Without a fingerprint: the factory one is not an edit; anything else is.
        assert!(!edited_by_hand(&Desk::default(), None));
        assert!(edited_by_hand(&d, None));
        let mut prefs = Desk::default();
        prefs.prefs.drag_files = false;
        assert!(edited_by_hand(&prefs, None));
        // The fingerprint is stable: the same input gives the same.
        assert_eq!(fingerprint(&d), sum);
    }
}
