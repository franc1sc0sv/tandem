//! Refresh the connection with the other machine (T-381): the "clean it and start again" button
//! for a link that is stuck on a stale address, a half-dead path or a discovery that went wrong.
//!
//! Everything happens on this machine, so it works even if the other does not answer: first the
//! keyboard and mouse session lets go (keys released, cursor back here), then the network cuts
//! every path, forgets what it had learned of where the peer is and starts looking again. The
//! pairing, the trust and the configuration are not touched.

use std::sync::Arc;
use std::time::Duration;

use tandem_proto::Reply;
use tokio::sync::watch;

use super::{Agent, NO_NETWORK, PoisonError};

/// What the network does on a refresh. It only acts locally.
pub trait LinkRefresh: Send + Sync + std::fmt::Debug {
    /// Whether there is anything to refresh (a paired peer): the reason if not.
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }

    /// Closes every connection with the peer, forgets the addresses and discovery state, and looks
    /// for it again. Returns before the new connections exist.
    fn refresh(&self) -> Result<(), String>;
}

/// The most a refresh waits for the input session to let go before cutting anyway: the session
/// ends the way a lost link does, which takes a few milliseconds, so this is only for a stuck one.
pub const INPUT_RELEASE_CAP: Duration = Duration::from_secs(2);

impl Agent {
    /// Whoever cuts and rebuilds the paths (the network, on start).
    pub fn set_link_refresh(&self, refresh: Arc<dyn LinkRefresh>) {
        *self
            .link_refresh
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(refresh);
    }

    /// `true` while a refresh is under way: the input engine opens no session and refuses the other
    /// machine's, so nothing is held across the cut.
    pub fn subscribe_refreshing(&self) -> watch::Receiver<bool> {
        self.refreshing.subscribe()
    }

    /// Whether the keyboard and mouse may cross now: shared by the desk's switch or the active
    /// scene (T-380, T-381) and no refresh of the connection under way.
    pub fn input_shared(&self) -> bool {
        !*self.refreshing.borrow() && self.desk().sharing_input(self.state().scene.as_deref())
    }

    /// Starts a refresh and answers at once; the connection comes back by itself. A second request
    /// while one runs is taken as the same one.
    pub(super) fn start_refresh(self: &Arc<Self>) -> Reply {
        let Some(hook) = self
            .link_refresh
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Reply::Rejected(NO_NETWORK.into());
        };
        if let Err(why) = hook.ready() {
            return Reply::Rejected(why);
        }
        if self.refreshing.send_replace(true) {
            return Reply::Done;
        }
        let agent = self.clone();
        tokio::spawn(async move {
            agent.release_input().await;
            tracing::info!("refreshing the connection: paths closed, looking for the peer again");
            if let Err(e) = hook.refresh() {
                tracing::warn!("could not refresh the connection: {e}");
            }
            agent.refreshing.send_replace(false);
        });
        Reply::Done
    }

    /// Waits for the keyboard and mouse session to end (with the gate closed it ends by itself).
    async fn release_input(&self) {
        let mut input = self.subscribe_input();
        let ended = async {
            while input.borrow_and_update().session {
                if input.changed().await.is_err() {
                    return;
                }
            }
        };
        if tokio::time::timeout(INPUT_RELEASE_CAP, ended)
            .await
            .is_err()
        {
            tracing::warn!("the input session did not end in time: cutting the paths anyway");
        }
    }
}
