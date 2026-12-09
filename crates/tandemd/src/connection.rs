//! The connection status the UI shows (T-371): one value, worked out here and not in each window.
//!
//! The link manager's active link goes `None` for a second or two many times an hour (a
//! ping window lost, the other agent stalled for a moment). That raw view stays in
//! [`PeerStatus::Paired::link`] for whoever needs it; the UI reads [`Connection`] instead:
//!
//! - with a path: `Connected`, or `Degraded` if the only path is Wi-Fi (shown subtly);
//! - with no path for less than [`GRACE`]: the last path is held as `Degraded(Unstable)`, so a
//!   blip never reaches the window;
//! - with no path for less than [`DEAD_AFTER`]: `Reconnecting`, worded without alarm;
//! - after that, or with the other machine off (turned off, or considered off by
//!   [`peer_watch`](crate::peer_watch) with its reason): `Disconnected`.
//!
//! [`Tracker`] is pure (the time comes from outside) and is tested with properties; [`run`] only
//! wakes it up at its deadlines and when the power state changes.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tandem_proto::{Connection, Degraded, Disconnected, Link, PeerStatus, PowerEvent};
use tokio::sync::{Notify, broadcast};
use tokio::time::Instant;

use crate::agent::Agent;

/// How long the last path is held after it drops before saying anything.
pub const GRACE: Duration = Duration::from_secs(3);

/// Without any path for this long the other machine counts as disconnected. It matches the
/// link manager's `dead_after` (T-365): until then a drop may still be a slow ping.
pub const DEAD_AFTER: Duration = Duration::from_secs(10);

/// The thresholds of [`Tracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub grace: Duration,
    pub dead_after: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            grace: GRACE,
            dead_after: DEAD_AFTER,
        }
    }
}

/// What the agent sees of the other machine at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    /// The active link (`None`: none sees the other agent).
    pub link: Option<Link>,
    /// The active link answers late or missed a ping without being dropped yet.
    pub suspect: bool,
    /// The agent's state has the other machine on.
    pub peer_on: bool,
    /// Why it was considered off, if the peer watch said so.
    pub off_reason: Option<String>,
}

/// Turns what is seen over time into the [`Connection`] the UI shows.
#[derive(Debug, Clone)]
pub struct Tracker {
    policy: Policy,
    /// The last path that worked: what a blip shows.
    held: Option<Link>,
    /// Since when there is no path.
    down_since: Option<Instant>,
    /// The other machine was on at the previous observation.
    peer_was_on: bool,
}

impl Tracker {
    pub fn new(policy: Policy) -> Self {
        Tracker {
            policy,
            held: None,
            down_since: None,
            peer_was_on: true,
        }
    }

    /// The connection at `now`, and when it may change on its own (without anything new seen).
    pub fn observe(&mut self, seen: &Seen, now: Instant) -> (Connection, Option<Instant>) {
        // Turned on again (Wake-on-LAN, by hand): the time it spent off is not a drop, and the
        // path it had an hour ago is not the one to hold.
        if seen.peer_on && !self.peer_was_on {
            self.down_since = None;
            self.held = None;
        }
        self.peer_was_on = seen.peer_on;
        if let Some(link) = seen.link {
            self.held = Some(link);
            self.down_since = None;
            let connection = if seen.suspect {
                Connection::Degraded {
                    link,
                    why: Degraded::Unstable,
                }
            } else if link == Link::Wifi {
                Connection::Degraded {
                    link,
                    why: Degraded::WifiOnly,
                }
            } else {
                Connection::Connected { link }
            };
            return (connection, None);
        }
        let since = *self.down_since.get_or_insert(now);
        if !seen.peer_on {
            let why = Disconnected::PeerOff {
                reason: seen.off_reason.clone(),
            };
            return (Connection::Disconnected { why }, None);
        }
        let down = now.saturating_duration_since(since);
        if down < self.policy.grace
            && let Some(link) = self.held
        {
            let why = Degraded::Unstable;
            return (
                Connection::Degraded { link, why },
                Some(since + self.policy.grace),
            );
        }
        if down < self.policy.dead_after {
            return (
                Connection::Reconnecting,
                Some(since + self.policy.dead_after),
            );
        }
        let secs = u32::try_from(down.as_secs()).unwrap_or(u32::MAX);
        let why = Disconnected::NoPath { secs };
        (Connection::Disconnected { why }, None)
    }
}

/// The tracker shared by the agent and [`run`]: the network writes the link and `run` wakes
/// it up at its deadlines.
///
/// The current peer and link live here, and each status is worked out and published under the
/// same lock: a refresh can never publish a link older than the one the network just set.
#[derive(Debug)]
pub struct Feed {
    inner: Mutex<FeedState>,
    changed: Notify,
}

#[derive(Debug)]
struct FeedState {
    policy: Policy,
    tracker: Tracker,
    /// The paired peer's name and its active link, as the network last set them.
    current: Option<(String, Option<Link>)>,
    suspect: bool,
    off_reason: Option<String>,
    next: Option<Instant>,
}

impl Default for Feed {
    fn default() -> Self {
        Feed::new(Policy::default())
    }
}

impl Feed {
    pub fn new(policy: Policy) -> Self {
        Feed {
            inner: Mutex::new(FeedState {
                policy,
                tracker: Tracker::new(policy),
                current: None,
                suspect: false,
                off_reason: None,
                next: None,
            }),
            changed: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, FeedState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The network sets the paired peer `name` and its active `link`; the resulting status is
    /// handed to `publish` while the lock is held. A new peer starts with no history.
    pub fn set(
        &self,
        name: String,
        link: Option<Link>,
        peer_on: impl FnOnce() -> bool,
        publish: impl FnOnce(PeerStatus),
    ) {
        let mut s = self.lock();
        if s.current.as_ref().is_none_or(|(n, _)| *n != name) {
            s.tracker = Tracker::new(s.policy);
            s.off_reason = None;
            s.suspect = false;
        }
        s.current = Some((name, link));
        self.publish(s, peer_on, publish);
    }

    /// Works the status out again with the current link (a deadline passed, the power state
    /// changed). Nothing without a paired peer.
    pub fn refresh(&self, peer_on: impl FnOnce() -> bool, publish: impl FnOnce(PeerStatus)) {
        let s = self.lock();
        if s.current.is_some() {
            self.publish(s, peer_on, publish);
        }
    }

    /// No paired peer any more: its history goes with it.
    pub fn forget(&self) {
        let mut s = self.lock();
        s.current = None;
        s.tracker = Tracker::new(s.policy);
        s.off_reason = None;
        s.suspect = false;
        s.next = None;
    }

    fn publish(
        &self,
        mut s: MutexGuard<'_, FeedState>,
        peer_on: impl FnOnce() -> bool,
        publish: impl FnOnce(PeerStatus),
    ) {
        let Some((name, link)) = s.current.clone() else {
            return;
        };
        let peer_on = peer_on();
        if peer_on {
            s.off_reason = None;
        }
        let seen = Seen {
            link,
            suspect: s.suspect,
            peer_on,
            off_reason: s.off_reason.clone(),
        };
        let (connection, next) = s.tracker.observe(&seen, Instant::now());
        s.next = next;
        publish(PeerStatus::Paired {
            name,
            link,
            connection,
        });
        drop(s);
        self.changed.notify_one();
    }

    /// The reason the peer watch gave for considering the other machine off.
    pub fn peer_lost(&self, reason: String) {
        self.lock().off_reason = Some(reason);
    }

    /// The active link answers late (`true`) or well again: it only changes the wording.
    pub fn set_suspect(&self, suspect: bool) {
        self.lock().suspect = suspect;
    }

    fn next(&self) -> Option<Instant> {
        self.lock().next
    }
}

/// Keeps the agent's [`PeerStatus`] up to date between link changes: at the tracker's deadlines,
/// when the power state changes and when the peer watch says why it considered the other off.
/// It ends with the agent.
pub async fn run(agent: Arc<Agent>) {
    let mut states = agent.subscribe();
    let mut power = agent.subscribe_power();
    loop {
        let next = agent.connection_feed().next();
        tokio::select! {
            () = sleep_until(next) => {}
            () = agent.connection_feed().changed.notified() => continue,
            changed = states.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            event = power.recv() => match event {
                Ok(PowerEvent::PeerLost { reason, .. }) => agent.connection_feed().peer_lost(reason),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
        agent.refresh_connection();
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn seen(link: Option<Link>) -> Seen {
        Seen {
            link,
            suspect: false,
            peer_on: true,
            off_reason: None,
        }
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn a_cable_is_connected_and_wifi_alone_is_degraded() {
        let mut t = Tracker::new(Policy::default());
        let now = Instant::now();
        assert_eq!(
            t.observe(&seen(Some(Link::Usb4)), now).0,
            Connection::Connected { link: Link::Usb4 }
        );
        assert_eq!(
            t.observe(&seen(Some(Link::Wifi)), now).0,
            Connection::Degraded {
                link: Link::Wifi,
                why: Degraded::WifiOnly
            }
        );
        let mut late = seen(Some(Link::Ethernet));
        late.suspect = true;
        assert_eq!(
            t.observe(&late, now).0,
            Connection::Degraded {
                link: Link::Ethernet,
                why: Degraded::Unstable
            }
        );
    }

    #[test]
    fn a_drop_is_held_then_reconnecting_then_disconnected() {
        let mut t = Tracker::new(Policy::default());
        let base = Instant::now();
        t.observe(&seen(Some(Link::Usb4)), base);
        let (c, next) = t.observe(&seen(None), at(base, 100));
        assert_eq!(
            c,
            Connection::Degraded {
                link: Link::Usb4,
                why: Degraded::Unstable
            }
        );
        assert_eq!(next, Some(at(base, 100) + GRACE));
        let (c, next) = t.observe(&seen(None), at(base, 3_100));
        assert_eq!(c, Connection::Reconnecting);
        assert_eq!(next, Some(at(base, 100) + DEAD_AFTER));
        let (c, next) = t.observe(&seen(None), at(base, 10_100));
        assert_eq!(
            c,
            Connection::Disconnected {
                why: Disconnected::NoPath { secs: 10 }
            }
        );
        assert_eq!(next, None);
        // Any path brings it back at once.
        let (c, _) = t.observe(&seen(Some(Link::Wifi)), at(base, 11_000));
        assert!(matches!(c, Connection::Degraded { .. }), "{c:?}");
    }

    #[test]
    fn never_connected_waits_as_reconnecting() {
        let mut t = Tracker::new(Policy::default());
        let base = Instant::now();
        assert_eq!(t.observe(&seen(None), base).0, Connection::Reconnecting);
    }

    #[test]
    fn a_peer_off_shows_its_reason() {
        let mut t = Tracker::new(Policy::default());
        let base = Instant::now();
        t.observe(&seen(Some(Link::Usb4)), base);
        let asleep = Seen {
            link: None,
            suspect: false,
            peer_on: false,
            off_reason: Some("it stopped answering (asleep?)".into()),
        };
        assert_eq!(
            t.observe(&asleep, at(base, 15_000)).0,
            Connection::Disconnected {
                why: Disconnected::PeerOff {
                    reason: Some("it stopped answering (asleep?)".into())
                }
            }
        );
        // Still answering while it shuts down: the path wins.
        let mut answering = asleep.clone();
        answering.link = Some(Link::Usb4);
        assert_eq!(
            t.observe(&answering, at(base, 15_100)).0,
            Connection::Connected { link: Link::Usb4 }
        );
    }

    /// Sets the link through the feed and returns what it published.
    fn set(feed: &Feed, name: &str, link: Option<Link>, on: bool) -> PeerStatus {
        let mut out = None;
        feed.set(name.into(), link, || on, |s| out = Some(s));
        out.expect("a paired peer always publishes")
    }

    #[test]
    fn feed_reports_the_reason_until_the_peer_is_on_again() {
        let feed = Feed::default();
        set(&feed, "PC", None, false);
        feed.peer_lost("asleep".into());
        let s = set(&feed, "PC", None, false);
        assert!(matches!(
            s,
            PeerStatus::Paired {
                connection: Connection::Disconnected {
                    why: Disconnected::PeerOff { reason: Some(_) }
                },
                ..
            }
        ));
        let s = set(&feed, "PC", Some(Link::Usb4), true);
        let PeerStatus::Paired { connection, .. } = s else {
            panic!("paired expected");
        };
        assert_eq!(connection, Connection::Connected { link: Link::Usb4 });
        let s = set(&feed, "PC", None, false);
        assert!(matches!(
            s,
            PeerStatus::Paired {
                connection: Connection::Disconnected {
                    why: Disconnected::PeerOff { reason: None }
                },
                ..
            }
        ));
    }

    #[test]
    fn a_peer_turned_on_again_starts_reconnecting_not_lost() {
        let mut t = Tracker::new(Policy::default());
        let base = Instant::now();
        t.observe(&seen(Some(Link::Usb4)), base);
        let off = Seen {
            link: None,
            suspect: false,
            peer_on: false,
            off_reason: None,
        };
        t.observe(&off, at(base, 1_000));
        // An hour off, then woken: it is coming back, not lost for an hour.
        let (c, _) = t.observe(&seen(None), at(base, 3_600_000));
        assert_eq!(c, Connection::Reconnecting);
        let (c, _) = t.observe(&seen(None), at(base, 3_600_000 + 9_000));
        assert_eq!(c, Connection::Reconnecting);
    }

    #[test]
    fn a_new_peer_starts_without_the_old_ones_history() {
        let feed = Feed::default();
        set(&feed, "PC", Some(Link::Usb4), true);
        feed.peer_lost("asleep".into());
        set(&feed, "PC", None, false);
        // Paired with another machine: nothing held from the old one, no old reason.
        let s = set(&feed, "Laptop", None, true);
        let PeerStatus::Paired { connection, .. } = s else {
            panic!("paired expected");
        };
        assert_eq!(connection, Connection::Reconnecting);
        // Forgotten: a refresh publishes nothing.
        feed.forget();
        let mut published = false;
        feed.refresh(|| true, |_| published = true);
        assert!(!published);
    }

    #[test]
    fn a_refresh_never_publishes_an_older_link() {
        // The race of the review: a refresh that read `None` must not publish after the
        // network set `Some`. Both go through the feed, so the last published is the last set.
        let feed = Arc::new(Feed::default());
        let last = Arc::new(Mutex::new(None::<PeerStatus>));
        let refresher = {
            let (feed, last) = (feed.clone(), last.clone());
            std::thread::spawn(move || {
                for _ in 0..20_000 {
                    feed.refresh(|| true, |s| *last.lock().unwrap() = Some(s));
                }
            })
        };
        for i in 0..20_000 {
            let link = (i % 2 == 0).then_some(Link::Usb4);
            feed.set(
                "PC".into(),
                link,
                || true,
                |s| *last.lock().unwrap() = Some(s),
            );
        }
        feed.set(
            "PC".into(),
            Some(Link::Usb4),
            || true,
            |s| *last.lock().unwrap() = Some(s),
        );
        refresher.join().unwrap();
        let got = last.lock().unwrap().clone();
        assert!(
            matches!(
                got,
                Some(PeerStatus::Paired {
                    link: Some(Link::Usb4),
                    connection: Connection::Connected { .. },
                    ..
                })
            ),
            "{got:?}"
        );
    }

    /// One step: the link is up or down for `ms`.
    fn steps() -> impl Strategy<Value = Vec<(bool, u64)>> {
        prop::collection::vec((any::<bool>(), 1u64..20_000), 1..40)
    }

    proptest! {
        /// No sequence of drops shorter than `dead_after` ever shows disconnected, and no drop
        /// shorter than the grace shows anything but the held path.
        #[test]
        fn blips_never_disconnect(steps in steps(), probe in 0u64..1_000) {
            let mut t = Tracker::new(Policy::default());
            let base = Instant::now();
            let mut now = 0u64;
            t.observe(&seen(Some(Link::Usb4)), at(base, now));
            for (up, ms) in steps {
                if up {
                    now += ms;
                    t.observe(&seen(Some(Link::Usb4)), at(base, now));
                    continue;
                }
                // A drop shorter than `dead_after`, looked at at several instants inside it.
                let len = ms.min(DEAD_AFTER.as_millis() as u64 - 1);
                let start = now;
                let mut look = 0;
                while look <= len {
                    let (c, _) = t.observe(&seen(None), at(base, start + look));
                    prop_assert!(!matches!(c, Connection::Disconnected { .. }), "{c:?} at {look} ms");
                    if look < GRACE.as_millis() as u64 {
                        prop_assert_eq!(c, Connection::Degraded { link: Link::Usb4, why: Degraded::Unstable });
                    }
                    look += 1 + probe;
                }
                now = start + len;
                // It comes back.
                now += 1;
                let (c, _) = t.observe(&seen(Some(Link::Usb4)), at(base, now));
                prop_assert_eq!(c, Connection::Connected { link: Link::Usb4 });
            }
        }

        /// A drop of `dead_after` or longer always ends as disconnected, whatever came before.
        #[test]
        fn a_long_drop_disconnects(steps in steps(), extra in 0u64..60_000) {
            let mut t = Tracker::new(Policy::default());
            let base = Instant::now();
            let mut now = 0u64;
            for (up, ms) in steps {
                let link = up.then_some(Link::Ethernet);
                t.observe(&seen(link), at(base, now));
                now += ms.min(DEAD_AFTER.as_millis() as u64 - 1);
                t.observe(&seen(link), at(base, now));
                now += 1;
                t.observe(&seen(Some(Link::Ethernet)), at(base, now));
            }
            let start = now;
            t.observe(&seen(None), at(base, start));
            let end = start + DEAD_AFTER.as_millis() as u64 + extra;
            let (c, next) = t.observe(&seen(None), at(base, end));
            prop_assert!(matches!(c, Connection::Disconnected { why: Disconnected::NoPath { .. } }), "{c:?}");
            prop_assert_eq!(next, None);
        }
    }
}
