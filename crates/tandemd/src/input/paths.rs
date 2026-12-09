//! The paths of the input and clipboard sessions (T-366): the agent follows the active
//! link and hands each new one, with its stream already open, to the session's driver, which
//! moves to it without ending. Whatever changes the link (a switch, a reconnect of the same
//! link with another connection) is a new path; the session does not need to know which.
//!
//! A *suspect* link (T-365: late Pongs, connection kept) is not a change: the manager keeps
//! it active while there is nowhere better, so no stream is opened and the session waits on
//! the same connection. Only a switch to a healthy link, or the redial after the manager
//! declares the link dead, brings a new path; the session's grace
//! ([`HealthConfig::session_grace`](tandem_link::manager::HealthConfig::session_grace)) is
//! longer than that redial.

use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use tandem_input::session::{Path, Paths};
use tandem_link::transport::ControlStream;
use tokio::sync::{mpsc, watch};

use crate::agent::IncomingChannel;

/// Opens a stream over each new link `links` announces and sends it through `tx`, until
/// `tx` closes. `same` says when two values are the same link (and connection): it is not
/// reopened. An open that fails or takes longer than `timeout` is retried after `retry`, or
/// at once if the link changes. With no link the next one is new even if it is the same.
pub async fn follow_links<L, T, E, F, Fut>(
    mut links: watch::Receiver<Option<L>>,
    same: impl Fn(&L, &L) -> bool,
    mut open: F,
    tx: mpsc::UnboundedSender<T>,
    retry: Duration,
    timeout: Duration,
) where
    L: Clone,
    E: Display,
    F: FnMut(L) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut last: Option<L> = None;
    loop {
        let current = links.borrow_and_update().clone();
        match current {
            None => last = None,
            Some(link) if !last.as_ref().is_some_and(|l| same(l, &link)) => {
                let opened = tokio::time::timeout(timeout, open(link.clone())).await;
                match opened {
                    Ok(Ok(item)) => {
                        if tx.send(item).is_err() {
                            return;
                        }
                        last = Some(link);
                    }
                    Ok(Err(e)) => {
                        tracing::debug!("a session stream could not be opened over the link: {e}");
                        retry_later(&mut links, &tx, retry).await;
                        continue;
                    }
                    Err(_) => {
                        tracing::debug!("opening a session stream over the link took too long");
                        retry_later(&mut links, &tx, retry).await;
                        continue;
                    }
                }
            }
            Some(_) => {}
        }
        tokio::select! {
            r = links.changed() => if r.is_err() { return },
            () = tx.closed() => return,
        }
    }
}

async fn retry_later<L, T>(
    links: &mut watch::Receiver<Option<L>>,
    tx: &mpsc::UnboundedSender<T>,
    retry: Duration,
) {
    tokio::select! {
        () = tokio::time::sleep(retry) => {}
        _ = links.changed() => {}
        () = tx.closed() => {}
    }
}

/// The input streams the other agent opens, as paths of the client's session.
pub struct Incoming<'a>(pub &'a mut mpsc::UnboundedReceiver<IncomingChannel>);

impl Paths for Incoming<'_> {
    fn next_path(&mut self) -> impl Future<Output = Option<Path>> + Send {
        let rx = &mut *self.0;
        async move {
            rx.recv().await.map(|inc| Path {
                conn: inc.conn,
                stream: inc.stream,
            })
        }
    }
}

impl tandem_clipboard::Streams for Incoming<'_> {
    fn next_stream(&mut self) -> impl Future<Output = Option<ControlStream>> + Send {
        let rx = &mut *self.0;
        async move { rx.recv().await.map(|inc| inc.stream) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link: its name and its connection number.
    type Link = (&'static str, u32);

    async fn next(rx: &mut mpsc::UnboundedReceiver<Link>) -> Link {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn each_new_link_or_connection_is_opened_once() {
        let (links_tx, links) = watch::channel(Some(("usb4", 1)));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(follow_links(
            links,
            |a: &Link, b: &Link| a == b,
            |l: Link| async move { Ok::<_, String>(l) },
            tx,
            Duration::from_millis(500),
            Duration::from_secs(1),
        ));
        assert_eq!(next(&mut rx).await, ("usb4", 1));
        // The same link announced again (a metric changed) is not reopened.
        links_tx.send_replace(Some(("usb4", 1)));
        links_tx.send_replace(Some(("wifi", 1)));
        assert_eq!(next(&mut rx).await, ("wifi", 1));
        // A reconnect of the same link is another connection: a new path.
        links_tx.send_replace(Some(("wifi", 2)));
        assert_eq!(next(&mut rx).await, ("wifi", 2));
        // With no link the same one coming back counts as new.
        links_tx.send_replace(None);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        links_tx.send_replace(Some(("wifi", 2)));
        assert_eq!(next(&mut rx).await, ("wifi", 2));
        drop(rx);
        links_tx.send_replace(Some(("usb4", 3)));
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_open_is_retried() {
        let (_links_tx, links) = watch::channel(Some(("usb4", 1)));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tries = 0;
        tokio::spawn(follow_links(
            links,
            |a: &Link, b: &Link| a == b,
            move |l: Link| {
                tries += 1;
                let n = tries;
                async move {
                    if n < 3 {
                        Err("refused".to_string())
                    } else {
                        Ok((l, n))
                    }
                }
            },
            tx,
            Duration::from_millis(500),
            Duration::from_secs(1),
        ));
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, (("usb4", 1), 3));
    }
}
