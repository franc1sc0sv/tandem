//! Exactly-once delivery of the input stream across paths (T-366).
//!
//! A QUIC stream is reliable only while its connection lives: what the server wrote on a
//! path that dropped may never have reached the client. A lost key release leaves
//! a key stuck; a key pressed twice types twice. So the messages that change the client's
//! state ([`StreamMsg::replayable`]) are numbered per session (implicitly: the stream
//! is ordered, both sides count), the server keeps them until the client confirms them
//! ([`StreamMsg::Ack`]) and, on a new path, sends them again from the oldest it still
//! has ([`Attach::first`]). The client skips what it had already applied.

use std::collections::VecDeque;

use super::msg::{Attach, StreamMsg};

/// Server side: what was sent and not confirmed yet, in order.
#[derive(Debug, Default)]
pub struct Outbox {
    /// Number of the first kept message.
    base: u64,
    msgs: VecDeque<StreamMsg>,
}

impl Outbox {
    /// Keeps `msg` (if it counts) until the client confirms it.
    pub fn push(&mut self, msg: StreamMsg) {
        if msg.replayable() {
            self.msgs.push_back(msg);
        }
    }

    /// The client applied the first `n` messages: they are no longer kept. An ack from
    /// the past or the future (it cannot happen) changes nothing it should not.
    pub fn ack(&mut self, n: u64) {
        while self.base < n && self.msgs.pop_front().is_some() {
            self.base += 1;
        }
    }

    /// Number of the oldest kept message.
    pub fn first(&self) -> u64 {
        self.base
    }

    /// Number the next message will have.
    pub fn next(&self) -> u64 {
        self.base + self.msgs.len() as u64
    }

    pub fn len(&self) -> usize {
        self.msgs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.msgs.is_empty()
    }

    /// What goes again on a new path, after its [`Attach`].
    pub fn pending(&self) -> impl Iterator<Item = &StreamMsg> {
        self.msgs.iter()
    }
}

/// Client side: how many messages of the session it applied and the number of the next
/// one on the current stream.
#[derive(Debug, Clone, Default)]
pub struct Inbox {
    received: u64,
    /// `None` until the stream's [`Attach`] arrives: before it nothing can be numbered.
    on_stream: Option<u64>,
}

/// What an [`Attach`] means to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    /// The same session: what is repeated is skipped and the rest applied.
    Continue,
    /// The client cannot continue (another session, or a gap it cannot fill): it starts
    /// over from [`Attach::remote`] and skips the whole replay.
    Restart,
}

impl Inbox {
    pub fn received(&self) -> u64 {
        self.received
    }

    /// A new stream: until its [`Attach`], nothing on it counts.
    pub fn new_stream(&mut self) {
        self.on_stream = None;
    }

    /// The stream's [`Attach`]. `same_session`: it is the session the client holds.
    pub fn attach(&mut self, a: &Attach, same_session: bool) -> Resume {
        // Continuing needs every message from `received` on: the replay starts at or
        // before it, and the server never sent fewer than the client applied.
        if same_session && a.first <= self.received && self.received <= a.next {
            self.on_stream = Some(a.first);
            Resume::Continue
        } else {
            self.received = a.next;
            self.on_stream = Some(a.first);
            Resume::Restart
        }
    }

    /// A replayable message arrived on the current stream: `Some(true)` if it has to be
    /// applied, `Some(false)` if it was already applied, `None` if it came before the
    /// stream's [`Attach`] (a protocol error).
    pub fn take(&mut self) -> Option<bool> {
        let n = self.on_stream.as_mut()?;
        let fresh = *n >= self.received;
        if fresh {
            self.received = *n + 1;
        }
        *n += 1;
        Some(fresh)
    }

    /// The session ended: the next one starts from zero.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::event::{HidUsage, KeyState};
    use crate::session::latency::Beat;

    fn key(id: u16) -> StreamMsg {
        StreamMsg::Key {
            usage: HidUsage::key(id),
            state: KeyState::Pressed,
            t_us: 0,
        }
    }

    fn attach(out: &Outbox, session: u64, epoch: u32) -> Attach {
        Attach {
            session,
            epoch,
            first: out.first(),
            next: out.next(),
            remote: None,
        }
    }

    #[test]
    fn only_what_changes_the_client_is_kept() {
        let mut out = Outbox::default();
        out.push(StreamMsg::Heartbeat(Beat {
            sent_us: 1,
            echo: None,
        }));
        out.push(StreamMsg::Ack(3));
        out.push(StreamMsg::Bye);
        assert!(out.is_empty());
        out.push(key(4));
        out.push(StreamMsg::Leave);
        assert_eq!((out.first(), out.next(), out.len()), (0, 2, 2));
        out.ack(1);
        assert_eq!((out.first(), out.next()), (1, 2));
        // Acks beyond what was sent do not move the count past it.
        out.ack(10);
        assert_eq!((out.first(), out.next()), (2, 2));
        out.push(key(5));
        assert_eq!(out.next(), 3);
    }

    #[test]
    fn nothing_counts_before_the_attach() {
        let mut inbox = Inbox::default();
        assert_eq!(inbox.take(), None);
        let out = Outbox::default();
        assert_eq!(inbox.attach(&attach(&out, 1, 0), true), Resume::Continue);
        assert_eq!(inbox.take(), Some(true));
        inbox.new_stream();
        assert_eq!(inbox.take(), None);
    }

    #[test]
    fn a_gap_restarts_and_skips_the_replay() {
        let mut inbox = Inbox::default();
        // The server already forgot messages 0..5 the client never applied.
        let a = Attach {
            session: 1,
            epoch: 1,
            first: 5,
            next: 8,
            remote: None,
        };
        assert_eq!(inbox.attach(&a, true), Resume::Restart);
        for _ in 5..8 {
            assert_eq!(inbox.take(), Some(false));
        }
        assert_eq!(inbox.take(), Some(true));
        assert_eq!(inbox.received(), 9);
    }

    proptest! {
        /// Whatever the cuts (how much of each path got through) and the acks, the client
        /// applies every message exactly once and in order.
        #[test]
        fn every_message_is_applied_once_and_in_order(
            plan in prop::collection::vec((1usize..20, 0usize..20, any::<bool>()), 1..8),
        ) {
            let mut out = Outbox::default();
            let mut inbox = Inbox::default();
            let mut applied = Vec::new();
            let mut sent = 0u16;
            for (epoch, (new, delivered, ack)) in plan.into_iter().enumerate() {
                // A new path: the Attach and the replay of what is kept.
                let a = attach(&out, 7, epoch as u32);
                let mut wire: Vec<StreamMsg> = out.pending().copied().collect();
                for _ in 0..new {
                    let m = key(sent);
                    sent += 1;
                    out.push(m);
                    wire.push(m);
                }
                // The path drops after `delivered` messages of what it carried.
                let r = inbox.attach(&a, epoch > 0);
                if epoch > 0 {
                    prop_assert_eq!(r, Resume::Continue);
                }
                for m in wire.iter().take(delivered) {
                    if inbox.take() == Some(true) {
                        applied.push(*m);
                    }
                }
                if ack {
                    out.ack(inbox.received());
                }
                inbox.new_stream();
            }
            // A last path that does not drop.
            let a = attach(&out, 7, 99);
            prop_assert_eq!(inbox.attach(&a, true), Resume::Continue);
            for m in out.pending() {
                if inbox.take() == Some(true) {
                    applied.push(*m);
                }
            }
            let expected: Vec<StreamMsg> = (0..sent).map(key).collect();
            prop_assert_eq!(applied, expected);
        }
    }
}
