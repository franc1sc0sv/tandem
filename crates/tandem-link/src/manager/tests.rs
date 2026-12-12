//! The manager with a transport double and the tokio clock paused: the
//! measured times are exact and there are no real waits.

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;

/// What a simulated link does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wire {
    Up,
    /// Cable disconnected: nothing answers or fails, just silence. A ping already sent
    /// gets its Pong once the wire is back (the transport retransmits it).
    Cut,
    /// The peer rejects the connection instantly.
    Refused,
}

#[derive(Debug, thiserror::Error)]
#[error("rejected")]
struct Refused;

#[derive(Default)]
struct FakeNet {
    wires: Mutex<HashMap<SocketAddr, Wire>>,
    /// The next ping on that address answers this late (a lost packet that the
    /// transport retransmits).
    slow_once: Mutex<HashMap<SocketAddr, Duration>>,
    /// Pongs answered per address.
    answered: Mutex<HashMap<SocketAddr, u32>>,
    connects: Mutex<u32>,
    /// Sessions the manager discarded (connections closed).
    closes: Mutex<u32>,
    /// Woken on every change of a wire.
    changed: tokio::sync::Notify,
}

impl FakeNet {
    fn set(&self, addr: SocketAddr, wire: Wire) {
        self.wires.lock().unwrap().insert(addr, wire);
        self.changed.notify_waiters();
    }

    fn connects(&self) -> u32 {
        *self.connects.lock().unwrap()
    }

    fn closes(&self) -> u32 {
        *self.closes.lock().unwrap()
    }

    fn slow_next_ping(&self, addr: SocketAddr, by: Duration) {
        self.slow_once.lock().unwrap().insert(addr, by);
    }

    fn pongs(&self, addr: SocketAddr) -> u32 {
        *self.answered.lock().unwrap().get(&addr).unwrap_or(&0)
    }

    fn get(&self, addr: SocketAddr) -> Wire {
        *self.wires.lock().unwrap().get(&addr).unwrap_or(&Wire::Cut)
    }
}

struct FakeProber(Arc<FakeNet>);

/// Handle = (address, connection number), to see reconnections.
type Handle = (SocketAddr, u32);

/// A connection: dropping it counts as closing it.
struct FakeSession {
    handle: Handle,
    net: Arc<FakeNet>,
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        *self.net.closes.lock().unwrap() += 1;
    }
}

impl Prober for FakeProber {
    type Session = FakeSession;
    type Handle = Handle;
    type Error = Refused;

    async fn connect(&self, addr: SocketAddr) -> Result<FakeSession, Refused> {
        match self.0.get(addr) {
            Wire::Up => {
                let mut n = self.0.connects.lock().unwrap();
                *n += 1;
                Ok(FakeSession {
                    handle: (addr, *n),
                    net: self.0.clone(),
                })
            }
            Wire::Refused => Err(Refused),
            Wire::Cut => std::future::pending().await,
        }
    }

    async fn ping(&self, s: &mut FakeSession) -> Result<(), Refused> {
        let addr = s.handle.0;
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.0.get(addr) {
                Wire::Up => break,
                Wire::Refused => return Err(Refused),
                Wire::Cut => changed.await,
            }
        }
        let slow = self.0.slow_once.lock().unwrap().remove(&addr);
        time::sleep(slow.unwrap_or(Duration::from_millis(2))).await;
        *self.0.answered.lock().unwrap().entry(addr).or_default() += 1;
        Ok(())
    }

    fn handle(s: &FakeSession) -> Handle {
        s.handle
    }
}

fn addr(kind: LinkKind) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 40000 + u16::from(kind.priority())))
}

fn cands(kinds: &[LinkKind]) -> Vec<LinkCandidate> {
    kinds
        .iter()
        .map(|&kind| LinkCandidate {
            kind,
            addr: addr(kind),
        })
        .collect()
}

struct Rig {
    net: Arc<FakeNet>,
    manager: LinkManager<Handle>,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    seen: Vec<LinkEvent>,
}

impl Rig {
    fn new(kinds: &[LinkKind], up: &[LinkKind]) -> Self {
        let net = Arc::new(FakeNet::default());
        for k in up {
            net.set(addr(*k), Wire::Up);
        }
        let (manager, events) = LinkManager::spawn(
            &cands(kinds),
            FakeProber(net.clone()),
            HealthConfig::default(),
        )
        .unwrap();
        Self {
            net,
            manager,
            events,
            seen: Vec::new(),
        }
    }

    async fn next(&mut self) -> LinkEvent {
        self.next_within(Duration::from_secs(30)).await
    }

    async fn next_within(&mut self, limit: Duration) -> LinkEvent {
        let e = time::timeout(limit, self.events.recv())
            .await
            .expect("no event arrived")
            .expect("the manager stopped");
        self.seen.push(e);
        e
    }

    async fn until_active(&mut self, kind: Option<LinkKind>) -> Duration {
        let start = Instant::now();
        while self.next().await.to != kind {}
        start.elapsed()
    }
}

/// DESIGN §6 and ACCEPTANCE F6: input moves to the next path in about 1 s (T-382 made it
/// 1.0 s from 0.6 s, so that a Pong that is late does not move it).
const MAX_SWITCH: Duration = Duration::from_millis(1100);

/// What the default timings give at worst: the cut lands right after a good ping of
/// the active link, so it is noticed at the next one (200 ms) after the patience for its
/// Pong (800 ms). The fake ping takes 2 ms, hence the slack.
const WORST_SWITCH: Duration = Duration::from_millis(1010);

#[tokio::test(start_paused = true)]
async fn preferred_dropping_switches_in_under_1_s_and_comes_back() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    let first_usb4 = rig.manager.active().unwrap().handle;

    rig.net.set(addr(Usb4), Wire::Cut);
    let took = rig.until_active(Some(Ethernet)).await;
    assert!(took < MAX_SWITCH, "switched in {took:?}");
    assert_eq!(rig.manager.active().unwrap().kind, Ethernet);

    rig.net.set(addr(Usb4), Wire::Up);
    let took = rig.until_active(Some(Usb4)).await;
    // Until the next ping (1 s) and then 3 s of good pings (hysteresis).
    let settle = HealthConfig::default().settle;
    assert!(
        took >= settle && took <= settle + Duration::from_millis(1100),
        "came back in {took:?}"
    );
    // T-365: the cut was shorter than `dead_after`, so it is the same connection.
    assert_eq!(rig.manager.active().unwrap().handle, first_usb4);
    assert_eq!(rig.net.closes(), 0);
}

const ALL_KINDS: [LinkKind; 3] = LinkKind::ALL;

/// Cuts USB4 for `cut` and restores it for `up`, `cycles` times.
async fn flap(net: &FakeNet, cycles: u32, cut: Duration, up: Duration) {
    for _ in 0..cycles {
        net.set(addr(LinkKind::Usb4), Wire::Cut);
        time::sleep(cut).await;
        net.set(addr(LinkKind::Usb4), Wire::Up);
        time::sleep(up).await;
    }
}

/// Events that already arrived, without waiting for more.
fn drain(rig: &mut Rig) -> Vec<LinkEvent> {
    let mut out = Vec::new();
    while let Ok(e) = rig.events.try_recv() {
        rig.seen.push(e);
        out.push(e);
    }
    out
}

#[tokio::test(start_paused = true)]
async fn a_flickering_usb4_does_not_move_the_link_and_returns_after_settling() {
    use LinkKind::*;
    // At different phases relative to the ping.
    for offset_ms in [0u64, 100, 250, 400, 600, 999] {
        let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
        rig.until_active(Some(Usb4)).await;
        time::sleep(Duration::from_millis(offset_ms)).await;

        // Cuts of 1.5 s, 0.5 s apart (the suspect threshold is 2 × 200 ms). The first ping that falls
        // in a cut moves to Ethernet; after that, 30 s of flickering without any change,
        // and the USB4 connection is never closed (T-365).
        let net = rig.net.clone();
        let ms = Duration::from_millis;
        let flapping = tokio::spawn(async move { flap(&net, 15, ms(1500), ms(500)).await });
        rig.until_active(Some(Ethernet)).await;
        flapping.await.unwrap();
        let during = drain(&mut rig);
        assert!(during.is_empty(), "offset {offset_ms} ms: {during:?}");
        assert_eq!(rig.manager.active().unwrap().kind, Ethernet);
        assert_eq!(rig.net.closes(), 0, "offset {offset_ms} ms");

        // Still: it returns to USB4 once it has been steady for the longer wait its drops
        // earned (T-364), at most MAX_SETTLE, plus a backup's patience and the next ping.
        let start = Instant::now();
        while rig.next_within(MAX_SETTLE * 2).await.to != Some(Usb4) {}
        let took = start.elapsed();
        let config = HealthConfig::default();
        assert!(
            took > config.settle * 2,
            "offset {offset_ms} ms: a flickering link came back after only {took:?}"
        );
        assert!(
            took <= config.backup_patience + MAX_SETTLE + Duration::from_millis(1100),
            "offset {offset_ms} ms: came back in {took:?}"
        );
    }
}

/// T-365: silences shorter than the suspect threshold (a cable that flickers for 350 ms, or
/// Wi-Fi's spikes) do not even move input: the late Pong arrives on the same connection.
#[tokio::test(start_paused = true)]
async fn short_silences_do_not_move_the_link_at_all() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    let usb4 = rig.manager.active().unwrap().handle;
    let ms = Duration::from_millis;
    flap(&rig.net, 43, ms(350), ms(350)).await;
    time::sleep(Duration::from_secs(1)).await;
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);
    assert_eq!(rig.manager.active().unwrap().handle, usb4);
    assert_eq!(rig.net.closes(), 0);
}

#[tokio::test(start_paused = true)]
async fn with_a_transaction_in_progress_it_only_switches_if_the_active_one_drops() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    rig.net.set(addr(Usb4), Wire::Cut);
    rig.until_active(Some(Ethernet)).await;

    let hold = rig.manager.hold();
    let second = rig.manager.hold();
    rig.net.set(addr(Usb4), Wire::Up);
    time::sleep(Duration::from_secs(10)).await;
    assert!(drain(&mut rig).is_empty());
    assert_eq!(rig.manager.active().unwrap().kind, Ethernet);

    // It does not go up until the last hold is released; then, right away.
    drop(second);
    time::sleep(Duration::from_millis(1)).await;
    assert!(drain(&mut rig).is_empty());
    let start = Instant::now();
    drop(hold);
    rig.until_active(Some(Usb4)).await;
    assert!(start.elapsed() < Duration::from_millis(10));

    // With a hold, if the active one drops it switches anyway.
    let _hold = rig.manager.hold();
    rig.net.set(addr(Usb4), Wire::Cut);
    let took = rig.until_active(Some(Ethernet)).await;
    assert!(took < MAX_SWITCH, "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn the_switch_respects_the_budget_at_any_phase_of_the_ping() {
    // Cuts the cable at every millisecond across more than one active ping period
    // and beyond a backup period, so the cut right after a good ping (the worst
    // case, T-310) is among them. With the old 1 s ping and 250 ms timeout that one
    // took ~1.25 s.
    let mut worst = Duration::ZERO;
    for offset_ms in (0u64..=420).chain([500, 999, 1000, 1001, 1299]) {
        let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
        rig.until_active(Some(LinkKind::Usb4)).await;
        time::sleep(Duration::from_millis(offset_ms)).await;
        rig.net.set(addr(LinkKind::Usb4), Wire::Cut);
        let took = rig.until_active(Some(LinkKind::Ethernet)).await;
        assert!(took < MAX_SWITCH, "cut at +{offset_ms} ms: {took:?}");
        assert!(took <= WORST_SWITCH, "cut at +{offset_ms} ms: {took:?}");
        worst = worst.max(took);
    }
    // The sweep did hit the worst case, not only the easy phases.
    assert!(worst >= Duration::from_millis(590), "worst {worst:?}");
}

#[tokio::test(start_paused = true)]
async fn a_cut_right_after_a_good_ping_switches_in_under_1_s() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    // Settle into the active link's cadence, then wait for one of its good pings to
    // land and cut the cable within the same millisecond.
    time::sleep(Duration::from_secs(2)).await;
    right_after_a_good_ping(&rig, Usb4).await;
    rig.net.set(addr(Usb4), Wire::Cut);
    let took = rig.until_active(Some(Ethernet)).await;
    assert!(took < MAX_SWITCH, "switched in {took:?}");
    assert!(
        took >= Duration::from_millis(590),
        "not the worst case: {took:?}"
    );
    assert!(took <= WORST_SWITCH, "switched in {took:?}");
}

/// Counts the Pongs on `kind` over `span`.
async fn pongs_over(rig: &Rig, kind: LinkKind, span: Duration) -> u32 {
    let before = rig.net.pongs(addr(kind));
    time::sleep(span).await;
    rig.net.pongs(addr(kind)) - before
}

/// Waits until a good ping on `kind` lands, within the same millisecond.
async fn right_after_a_good_ping(rig: &Rig, kind: LinkKind) {
    let pongs = rig.net.pongs(addr(kind));
    while rig.net.pongs(addr(kind)) == pongs {
        time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_fast_pace_follows_the_active_link_after_a_failover() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(2)).await;
    // While USB4 carries the traffic, it is pinged ~5 times a second and the backups
    // once a second.
    let span = Duration::from_secs(5);
    let (usb4, eth, wifi) = tokio::join!(
        pongs_over(&rig, Usb4, span),
        pongs_over(&rig, Ethernet, span),
        pongs_over(&rig, Wifi, span),
    );
    assert!(
        (24..=26).contains(&usb4),
        "USB4 active: {usb4} pongs in 5 s"
    );
    assert!(
        (4..=6).contains(&eth),
        "Ethernet backup: {eth} pongs in 5 s"
    );
    assert!((4..=6).contains(&wifi), "Wi-Fi backup: {wifi} pongs in 5 s");

    rig.net.set(addr(Usb4), Wire::Cut);
    rig.until_active(Some(Ethernet)).await;
    time::sleep(Duration::from_secs(2)).await;

    // The promoted backup now gets the fast pace; Wi-Fi stays at 1 per second.
    let (eth, wifi) = tokio::join!(
        pongs_over(&rig, Ethernet, span),
        pongs_over(&rig, Wifi, span)
    );
    assert!(
        (24..=26).contains(&eth),
        "Ethernet active: {eth} pongs in 5 s"
    );
    assert!((4..=6).contains(&wifi), "Wi-Fi backup: {wifi} pongs in 5 s");

    // So a second cut in a row, at its worst phase, is just as fast.
    right_after_a_good_ping(&rig, Ethernet).await;
    rig.net.set(addr(Ethernet), Wire::Cut);
    let took = rig.until_active(Some(Wifi)).await;
    assert!(took <= WORST_SWITCH, "Ethernet → Wi-Fi in {took:?}");
    assert!(
        took >= Duration::from_millis(590),
        "not the worst case: {took:?}"
    );
}

/// Checks every 50 ms over `span` that `kind` stays the active link.
async fn stays_active(rig: &Rig, kind: LinkKind, span: Duration) {
    let end = Instant::now() + span;
    while Instant::now() < end {
        let active = rig.manager.active().map(|a| a.kind);
        assert_eq!(active, Some(kind), "at {:?}", end - Instant::now());
        time::sleep(Duration::from_millis(50)).await;
    }
}

/// T-365, criterion 1: stalls of 1, 3 and 8 s of the only link. Input has nowhere else to go,
/// so the link stays the active one, suspect, and its connection is never closed.
#[tokio::test(start_paused = true)]
async fn without_a_backup_a_stall_never_leaves_the_link_nor_closes_it() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &[Wifi]);
    rig.until_active(Some(Wifi)).await;
    let wifi = rig.manager.active().unwrap().handle;
    for secs in [1, 3, 8] {
        right_after_a_good_ping(&rig, Wifi).await;
        rig.net.set(addr(Wifi), Wire::Cut);
        let mut watch = rig.manager.watch();
        let check = stays_active(&rig, Wifi, Duration::from_secs(secs));
        let (_, seen) = tokio::join!(check, async {
            time::timeout(
                Duration::from_secs(secs),
                watch.wait_for(|s| s.links.iter().any(|l| l.kind == Wifi && l.suspect)),
            )
            .await
            .is_ok()
        });
        assert!(seen, "{secs} s: the stalled link is not shown suspect");
        rig.net.set(addr(Wifi), Wire::Up);
        stays_active(&rig, Wifi, Duration::from_secs(2)).await;
        let links = rig.manager.links();
        assert!(links.iter().all(|l| !l.suspect), "{secs} s: {links:?}");
    }
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);
    assert_eq!(rig.manager.active().unwrap().handle, wifi);
    assert_eq!(rig.net.closes(), 0);
    assert_eq!(rig.net.connects(), 1);
}

/// T-365, criterion 2: the same stalls with a healthy backup move input to it in under 1 s,
/// and back after the link's settle (longer each time, T-364), over the same connection.
#[tokio::test(start_paused = true)]
async fn with_a_backup_a_stall_moves_input_and_keeps_the_connection() {
    use LinkKind::*;
    let config = HealthConfig::default();
    let mut rig = Rig::new(&[Usb4, Ethernet], &[Usb4, Ethernet]);
    rig.until_active(Some(Usb4)).await;
    let usb4 = rig.manager.active().unwrap().handle;
    time::sleep(Duration::from_secs(2)).await;
    let eth = rig.manager.snapshot().handles[&Ethernet];
    for (i, secs) in [1u64, 3, 8].into_iter().enumerate() {
        time::sleep(Duration::from_secs(2)).await;
        let cut = Instant::now();
        rig.net.set(addr(Usb4), Wire::Cut);
        let took = rig.until_active(Some(Ethernet)).await;
        assert!(took < MAX_SWITCH, "{secs} s: switched in {took:?}");
        assert_eq!(rig.manager.active().unwrap().handle, eth);
        time::sleep_until(cut + Duration::from_secs(secs)).await;
        rig.net.set(addr(Usb4), Wire::Up);
        let took = rig.until_active(Some(Usb4)).await;
        let settle = config.settle * (1 << i);
        assert!(
            took >= settle && took <= settle + config.ping_interval + Duration::from_millis(100),
            "{secs} s: came back in {took:?}"
        );
        assert_eq!(rig.manager.active().unwrap().handle, usb4, "{secs} s");
    }
    assert_eq!(rig.net.closes(), 0);
    assert_eq!(rig.net.connects(), 2);
}

/// T-365, criterion 3: both links stall at once (the peer froze). Nothing is torn down
/// while under `dead_after`; past it, the links are dead and dialled again.
#[tokio::test(start_paused = true)]
async fn when_every_link_stalls_nothing_is_torn_down_until_dead_after() {
    use LinkKind::*;
    let config = HealthConfig::default();
    let mut rig = Rig::new(&[Usb4, Wifi], &[Usb4, Wifi]);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(2)).await;
    let mut watch = rig.manager.watch();
    let both = |net: &FakeNet, wire| {
        net.set(addr(Usb4), wire);
        net.set(addr(Wifi), wire);
    };
    both(&rig.net, Wire::Cut);
    // The active link is never `None` in any snapshot.
    let none = tokio::spawn(async move { watch.wait_for(|s| s.active.is_none()).await.is_ok() });
    time::sleep(Duration::from_secs(8)).await;
    both(&rig.net, Wire::Up);
    time::sleep(Duration::from_secs(1)).await;
    assert!(!none.is_finished(), "the active link went to None");
    none.abort();
    assert!(rig.manager.active().is_some());
    assert!(
        drain(&mut rig).iter().all(|e| e.to.is_some()),
        "{:?}",
        rig.seen
    );
    assert_eq!(rig.net.closes(), 0);
    assert_eq!(rig.net.connects(), 2);

    // Past `dead_after` without any answer: dead, the connections closed and dialled again.
    time::sleep(Duration::from_secs(2)).await;
    both(&rig.net, Wire::Cut);
    let took = rig.until_active(None).await;
    assert!(
        took >= config.dead_after && took <= config.dead_after + config.ping_interval * 2,
        "{took:?}"
    );
    assert_eq!(rig.net.closes(), 2);
    both(&rig.net, Wire::Up);
    while rig.manager.active().is_none() {
        rig.next().await;
    }
    assert_eq!(rig.net.connects(), 4);
}

/// T-365, criterion 4: this agent's runtime froze for 5 s while a ping waited for its Pong
/// (the PC on 2026-12-09). The late timer is not counted as misses: nothing switches.
#[tokio::test(start_paused = true)]
async fn a_frozen_local_runtime_counts_no_misses() {
    use LinkKind::*;
    let mut rig = Rig::new(&[Usb4, Ethernet], &[Usb4, Ethernet]);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(3)).await;
    right_after_a_good_ping(&rig, Usb4).await;
    rig.net.set(addr(Usb4), Wire::Cut);
    // The next ping goes out at 200 ms and waits for its Pong.
    time::sleep(Duration::from_millis(250)).await;
    // Frozen: the clock jumps 5 s at once, so the ping's timer fires 5 s late.
    time::advance(Duration::from_secs(5)).await;
    rig.net.set(addr(Usb4), Wire::Up);
    time::sleep(Duration::from_secs(2)).await;
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);
    assert_eq!(rig.manager.active().unwrap().kind, Usb4);
    assert!(rig.manager.links().iter().all(|l| !l.suspect));
    assert_eq!(rig.net.closes(), 0);
}

/// The same 5 s of silence coming from the network is a switch: a guard that the test above
/// really exercises the detection.
#[tokio::test(start_paused = true)]
async fn a_real_silence_of_the_same_length_does_switch() {
    use LinkKind::*;
    let mut rig = Rig::new(&[Usb4, Ethernet], &[Usb4, Ethernet]);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(3)).await;
    right_after_a_good_ping(&rig, Usb4).await;
    rig.net.set(addr(Usb4), Wire::Cut);
    time::sleep(Duration::from_millis(5250)).await;
    rig.net.set(addr(Usb4), Wire::Up);
    let e = rig.next().await;
    assert_eq!((e.from, e.to), (Some(Usb4), Some(Ethernet)));
    assert_eq!(rig.net.closes(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_single_missed_probe_does_not_switch() {
    use LinkKind::*;
    let config = HealthConfig::default();
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(2)).await;

    // The Pong misses one window and arrives in the next one, many times over.
    let late = config.ping_timeout + config.ping_timeout / 2;
    for _ in 0..20 {
        rig.net.slow_next_ping(addr(Usb4), late);
        time::sleep(Duration::from_secs(1)).await;
    }
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);
    assert_eq!(rig.manager.active().unwrap().kind, Usb4);

    // Waiting out the whole patience without the Pong is a drop.
    rig.net
        .slow_next_ping(addr(Usb4), config.active_patience + config.ping_timeout);
    let took = rig.until_active(Some(Ethernet)).await;
    assert!(took < MAX_SWITCH, "switched in {took:?}");
}

/// T-382: in the field 85 % of the late Pongs of the active link came back in under a second
/// and every one of them moved input to the other link and back (several hundred swaps in two
/// days). A Pong that is late by half a second keeps the active link where it is.
#[tokio::test(start_paused = true)]
async fn a_pong_late_by_half_a_second_does_not_move_the_active_link() {
    use LinkKind::*;
    let config = HealthConfig::default();
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(5)).await;

    let late = config.active_patience - config.ping_timeout;
    assert!(late > config.ping_timeout * config.misses_to_drop);
    for _ in 0..20 {
        rig.net.slow_next_ping(addr(Usb4), late);
        time::sleep(Duration::from_secs(2)).await;
    }
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);
    assert_eq!(rig.manager.active().unwrap().kind, Usb4);
    assert!(rig.manager.links().iter().all(|l| !l.suspect));

    // A Pong that does not come within the patience does move it, still in about a second.
    rig.net
        .slow_next_ping(addr(Usb4), config.active_patience + config.ping_timeout);
    let took = rig.until_active(Some(Ethernet)).await;
    assert!(
        took <= config.worst_detection() + Duration::from_millis(10),
        "{took:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_immediate_rejection_counts_as_a_drop() {
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(LinkKind::Usb4)).await;
    rig.net.set(addr(LinkKind::Usb4), Wire::Refused);
    let took = rig.until_active(Some(LinkKind::Ethernet)).await;
    assert!(took <= Duration::from_secs(1), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn with_only_wifi_everything_goes_over_wifi() {
    let mut rig = Rig::new(&ALL_KINDS, &[LinkKind::Wifi]);
    rig.until_active(Some(LinkKind::Wifi)).await;
    // Without the rule "Wi-Fi carries no data" (DECISIONS A2): the active one is for everything.
    let active = rig.manager.active().unwrap();
    assert_eq!(active.kind, LinkKind::Wifi);
    assert_eq!(active.addr, addr(LinkKind::Wifi));

    // When a cable connects, everything moves to it.
    rig.net.set(addr(LinkKind::Ethernet), Wire::Up);
    let e = rig.next().await;
    assert_eq!(e.to, Some(LinkKind::Ethernet));
    assert_eq!(rig.manager.active().unwrap().kind, LinkKind::Ethernet);
}

#[tokio::test(start_paused = true)]
async fn without_links_there_is_no_active_one() {
    let rig = Rig::new(&ALL_KINDS, &[]);
    time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.manager.active(), None);
    assert!(rig.manager.links().iter().all(|l| l.rtt.is_none()));
}

#[tokio::test(start_paused = true)]
async fn events_come_out_in_order_and_chained() {
    use LinkKind::*;
    let mut rig = Rig::new(&ALL_KINDS, &[Wifi]);
    rig.until_active(Some(Wifi)).await;
    rig.net.set(addr(Ethernet), Wire::Up);
    rig.until_active(Some(Ethernet)).await;
    rig.net.set(addr(Usb4), Wire::Up);
    rig.until_active(Some(Usb4)).await;
    rig.net.set(addr(Usb4), Wire::Cut);
    rig.net.set(addr(Ethernet), Wire::Cut);
    rig.until_active(Some(Wifi)).await;
    rig.net.set(addr(Wifi), Wire::Cut);
    rig.until_active(None).await;
    rig.net.set(addr(Usb4), Wire::Up);
    rig.until_active(Some(Usb4)).await;

    for (i, e) in rig.seen.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
        let prev = i.checked_sub(1).and_then(|p| rig.seen[p].to);
        assert_eq!(e.from, prev, "event {i}: {e:?}");
    }
    let tos: Vec<_> = rig.seen.iter().map(|e| e.to).collect();
    assert_eq!(tos.first(), Some(&Some(Wifi)));
    assert_eq!(tos.last(), Some(&Some(Usb4)));
    assert!(tos.contains(&None));
}

#[tokio::test(start_paused = true)]
async fn the_snapshot_shows_each_links_health() {
    let mut rig = Rig::new(&[LinkKind::Wifi, LinkKind::Ethernet], &[LinkKind::Ethernet]);
    rig.until_active(Some(LinkKind::Ethernet)).await;
    let snap = rig.manager.snapshot();
    assert!(snap.active.is_some());
    assert_eq!(
        snap.links.iter().map(|l| l.kind).collect::<Vec<_>>(),
        [LinkKind::Ethernet, LinkKind::Wifi]
    );
    assert_eq!(snap.links[0].rtt, Some(Duration::from_millis(2)));
    assert_eq!(snap.links[1].rtt, None);

    let mut watch = rig.manager.watch();
    rig.net.set(addr(LinkKind::Ethernet), Wire::Cut);
    // Suspect first, with its connection and last round trip; dead after `dead_after`.
    let snap = time::timeout(
        Duration::from_secs(1),
        watch.wait_for(|s| s.links[0].suspect),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert_eq!(snap.active.map(|a| a.kind), Some(LinkKind::Ethernet));
    assert_eq!(snap.links[0].rtt, Some(Duration::from_millis(2)));
    let snap = time::timeout(
        HealthConfig::default().dead_after + Duration::from_secs(1),
        watch.wait_for(|s| s.active.is_none()),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert!(snap.active.is_none());
}

#[tokio::test(start_paused = true)]
async fn dropping_the_manager_stops_the_pings() {
    let mut rig = Rig::new(&ALL_KINDS, &ALL_KINDS);
    rig.until_active(Some(LinkKind::Usb4)).await;
    let Rig {
        net,
        manager,
        mut events,
        ..
    } = rig;
    drop(manager);
    // The event queue closes and no more connections are opened.
    assert!(
        time::timeout(Duration::from_secs(5), async {
            while events.recv().await.is_some() {}
        })
        .await
        .is_ok()
    );
    let before = *net.connects.lock().unwrap();
    net.set(addr(LinkKind::Usb4), Wire::Cut);
    time::sleep(Duration::from_secs(5)).await;
    net.set(addr(LinkKind::Usb4), Wire::Up);
    time::sleep(Duration::from_secs(5)).await;
    assert_eq!(*net.connects.lock().unwrap(), before);
}

#[tokio::test]
async fn an_invalid_config_is_rejected() {
    let net = Arc::new(FakeNet::default());
    for bad in [
        HealthConfig {
            ping_interval: Duration::ZERO,
            ..HealthConfig::default()
        },
        HealthConfig {
            active_ping_interval: Duration::ZERO,
            ..HealthConfig::default()
        },
        HealthConfig {
            misses_to_drop: 0,
            ..HealthConfig::default()
        },
    ] {
        assert_eq!(
            LinkManager::spawn(&cands(&ALL_KINDS), FakeProber(net.clone()), bad).err(),
            Some(ManagerError::ZeroDuration)
        );
    }
    assert_eq!(
        LinkManager::spawn(&[], FakeProber(net.clone()), HealthConfig::default()).err(),
        Some(ManagerError::NoCandidates)
    );
    let dup = cands(&[LinkKind::Usb4, LinkKind::Usb4]);
    assert_eq!(
        LinkManager::spawn(&dup, FakeProber(net), HealthConfig::default()).err(),
        Some(ManagerError::DuplicateLink(LinkKind::Usb4))
    );
}

#[test]
fn the_default_budget_meets_the_design() {
    let c = HealthConfig::default();
    assert_eq!(c.ping_interval, Duration::from_secs(1));
    assert_eq!(c.active_ping_interval, Duration::from_millis(200));
    assert_eq!(c.ping_timeout, Duration::from_millis(200));
    assert_eq!(c.misses_to_drop, 2);
    assert_eq!(c.active_patience, Duration::from_millis(800));
    assert_eq!(c.worst_detection(), Duration::from_millis(1000));
    assert!(c.worst_detection() < MAX_SWITCH);
}

#[tokio::test(start_paused = true)]
async fn a_link_that_appears_is_pinged_and_becomes_the_active_one() {
    let mut rig = Rig::new(&[LinkKind::Wifi], &[LinkKind::Wifi]);
    rig.until_active(Some(LinkKind::Wifi)).await;

    rig.net.set(addr(LinkKind::Usb4), Wire::Up);
    let usb4 = cands(&[LinkKind::Usb4])[0];
    rig.manager.control().add(usb4).unwrap();
    let took = rig.until_active(Some(LinkKind::Usb4)).await;
    assert!(took <= Duration::from_secs(2), "{took:?}");
    let kinds: Vec<_> = rig.manager.links().iter().map(|l| l.kind).collect();
    assert_eq!(kinds, [LinkKind::Usb4, LinkKind::Wifi]);
}

#[tokio::test(start_paused = true)]
async fn removing_the_active_one_moves_to_the_next_at_once_even_with_a_hold() {
    let mut rig = Rig::new(
        &[LinkKind::Usb4, LinkKind::Wifi],
        &[LinkKind::Usb4, LinkKind::Wifi],
    );
    rig.until_active(Some(LinkKind::Usb4)).await;
    time::sleep(Duration::from_secs(2)).await;
    let _hold = rig.manager.hold();

    rig.manager.control().remove(LinkKind::Usb4).unwrap();
    let took = rig.until_active(Some(LinkKind::Wifi)).await;
    assert!(took < Duration::from_millis(100), "{took:?}");
    assert_eq!(rig.manager.links().len(), 1);
    assert_eq!(rig.manager.active().map(|a| a.kind), Some(LinkKind::Wifi));
}

#[tokio::test(start_paused = true)]
async fn the_link_that_returns_after_being_removed_waits_for_the_hysteresis() {
    let mut rig = Rig::new(
        &[LinkKind::Usb4, LinkKind::Wifi],
        &[LinkKind::Usb4, LinkKind::Wifi],
    );
    rig.until_active(Some(LinkKind::Usb4)).await;
    time::sleep(Duration::from_secs(2)).await;
    let control = rig.manager.control();
    control.remove(LinkKind::Usb4).unwrap();
    rig.until_active(Some(LinkKind::Wifi)).await;

    // The cable comes back: until it has gone `settle` without cuts, traffic stays on Wi-Fi.
    control.add(cands(&[LinkKind::Usb4])[0]).unwrap();
    time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.manager.active().map(|a| a.kind), Some(LinkKind::Wifi));
    let took = rig.until_active(Some(LinkKind::Usb4)).await;
    assert!(took <= Duration::from_secs(3), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn removing_a_link_that_is_not_there_does_nothing() {
    let mut rig = Rig::new(&[LinkKind::Wifi], &[LinkKind::Wifi]);
    rig.until_active(Some(LinkKind::Wifi)).await;
    rig.manager.control().remove(LinkKind::Ethernet).unwrap();
    time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.manager.active().map(|a| a.kind), Some(LinkKind::Wifi));
    assert_eq!(rig.seen.len(), 1);
}

/// mDNS flickers and the cable's address with it (2026-11-24): each new address replaced the
/// healthy link, which dropped its connection and the input and clipboard sessions over it.
/// A healthy link keeps its connection; the new address is the one dialled once it drops.
#[tokio::test(start_paused = true)]
async fn a_new_address_for_a_healthy_link_keeps_its_connection() {
    use LinkKind::*;
    let mut rig = Rig::new(&[Usb4, Wifi], &[Usb4, Wifi]);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(2)).await;
    let before = rig.manager.active().unwrap();

    let other = SocketAddr::from(([127, 0, 0, 2], 40001));
    rig.net.set(other, Wire::Up);
    let control = rig.manager.control();
    for _ in 0..5 {
        control
            .add(LinkCandidate {
                kind: Usb4,
                addr: other,
            })
            .unwrap();
        time::sleep(Duration::from_millis(500)).await;
        control
            .add(LinkCandidate {
                kind: Usb4,
                addr: addr(Usb4),
            })
            .unwrap();
        time::sleep(Duration::from_millis(500)).await;
    }
    control
        .add(LinkCandidate {
            kind: Usb4,
            addr: other,
        })
        .unwrap();
    time::sleep(Duration::from_secs(3)).await;
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);
    assert_eq!(rig.manager.active(), Some(before));

    // Once the old address stops answering, the link comes back over the new one.
    rig.net.set(addr(Usb4), Wire::Cut);
    rig.until_active(Some(Wifi)).await;
    rig.until_active(Some(Usb4)).await;
    assert_eq!(rig.manager.active().unwrap().addr, other);
    assert_eq!(rig.manager.active().unwrap().handle.0, other);
}

/// A link that is down takes a new address at once.
#[tokio::test(start_paused = true)]
async fn a_new_address_for_a_link_that_is_down_is_dialled_at_once() {
    use LinkKind::*;
    let mut rig = Rig::new(&[Usb4, Wifi], &[Wifi]);
    rig.until_active(Some(Wifi)).await;
    let other = SocketAddr::from(([127, 0, 0, 2], 40001));
    rig.net.set(other, Wire::Up);
    rig.manager
        .control()
        .add(LinkCandidate {
            kind: Usb4,
            addr: other,
        })
        .unwrap();
    let took = rig.until_active(Some(Usb4)).await;
    assert!(took <= Duration::from_secs(1), "{took:?}");
    assert_eq!(rig.manager.active().unwrap().addr, other);
}

/// Wi-Fi's round trip spikes to hundreds of milliseconds every few minutes (the Mac's radio:
/// 241 ms in 90 s of pings on 2026-11-24, and the PC logged ~1000 Wi-Fi drops a day). A backup
/// is not what carries input, so such a spike does not drop it nor reopen its connection.
#[tokio::test(start_paused = true)]
async fn a_backup_rides_out_latency_spikes_and_keeps_its_connection() {
    use LinkKind::*;
    let config = HealthConfig::default();
    let mut rig = Rig::new(&[Usb4, Wifi], &[Usb4, Wifi]);
    rig.until_active(Some(Usb4)).await;
    time::sleep(Duration::from_secs(3)).await;
    let connects = *rig.net.connects.lock().unwrap();
    let spike = Duration::from_millis(900);
    assert!(spike > config.ping_timeout * config.misses_to_drop);
    for _ in 0..10 {
        rig.net.slow_next_ping(addr(Wifi), spike);
        for _ in 0..30 {
            time::sleep(Duration::from_millis(100)).await;
            let wifi = rig.manager.links().into_iter().find(|l| l.kind == Wifi);
            assert!(wifi.is_some_and(|l| l.rtt.is_some()), "Wi-Fi went down");
        }
    }
    assert_eq!(*rig.net.connects.lock().unwrap(), connects);
    assert!(drain(&mut rig).is_empty(), "{:?}", rig.seen);

    // A backup that is really cut is seen suspect within its patience, and dead (its
    // connection closed) only after `dead_after`.
    rig.net.set(addr(Wifi), Wire::Cut);
    let start = Instant::now();
    let mut watch = rig.manager.watch();
    watch
        .wait_for(|s| s.links.iter().any(|l| l.kind == Wifi && l.suspect))
        .await
        .unwrap();
    let took = start.elapsed();
    assert!(
        took <= config.ping_interval + config.backup_patience + Duration::from_millis(10),
        "{took:?}"
    );
    assert_eq!(rig.net.closes(), 0);
    watch
        .wait_for(|s| s.links.iter().any(|l| l.kind == Wifi && l.rtt.is_none()))
        .await
        .unwrap();
    let took = start.elapsed();
    assert!(
        took >= config.dead_after && took <= config.ping_interval + config.dead_after,
        "{took:?}"
    );
    assert_eq!(rig.net.closes(), 1);
}

mod stalls {
    use proptest::prelude::*;

    use super::*;

    /// One silence: which links go quiet, for how long, and how long until the next.
    #[derive(Debug, Clone, Copy)]
    struct Silence {
        usb4: bool,
        wifi: bool,
        for_ms: u64,
        then_ms: u64,
    }

    fn silence() -> impl Strategy<Value = Silence> {
        // Strictly shorter than `dead_after` (10 s), with margin for the ping in flight.
        (any::<bool>(), any::<bool>(), 0u64..9_500, 0u64..4_000).prop_map(
            |(usb4, wifi, for_ms, then_ms)| Silence {
                usb4,
                wifi: wifi || !usb4,
                for_ms,
                then_ms,
            },
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// T-365, criterion 5: whatever the late Pongs (shorter than `dead_after`), no
        /// connection is closed and the active link is never `None`.
        #[test]
        fn late_pongs_never_close_a_connection_nor_leave_input_without_a_link(
            silences in prop::collection::vec(silence(), 1..8),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap();
            let (went_none, closes, connects, tos) = rt.block_on(async {
                use LinkKind::*;
                let mut rig = Rig::new(&[Usb4, Wifi], &[Usb4, Wifi]);
                rig.until_active(Some(Usb4)).await;
                time::sleep(Duration::from_secs(2)).await;
                let mut watch = rig.manager.watch();
                let none = tokio::spawn(async move {
                    watch.wait_for(|s| s.active.is_none()).await.is_ok()
                });
                for s in silences {
                    let quiet: Vec<_> = [(Usb4, s.usb4), (Wifi, s.wifi)]
                        .into_iter()
                        .filter_map(|(k, q)| q.then_some(k))
                        .collect();
                    for k in &quiet {
                        rig.net.set(addr(*k), Wire::Cut);
                    }
                    time::sleep(Duration::from_millis(s.for_ms)).await;
                    for k in &quiet {
                        rig.net.set(addr(*k), Wire::Up);
                    }
                    // The Pongs that were waiting arrive before the next silence.
                    time::sleep(Duration::from_millis(s.then_ms + 50)).await;
                }
                let went_none = none.is_finished();
                none.abort();
                let tos: Vec<_> = drain(&mut rig).iter().map(|e| e.to).collect();
                (went_none, rig.net.closes(), rig.net.connects(), tos)
            });
            prop_assert!(!went_none, "the active link went to None: {:?}", tos);
            prop_assert_eq!(closes, 0);
            prop_assert_eq!(connects, 2);
            prop_assert!(tos.iter().all(Option::is_some), "{:?}", tos);
        }
    }
}
