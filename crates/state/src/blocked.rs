//! The artists the account asked never to be played, on a server that keeps such a list. Their
//! songs stay listed, greyed, and play when picked, but the queue never comes to them on its own.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::{Context, Entity, Task};
use music::features::BlockedArtists;
use music::{ArtistRef, Track};

use crate::{Io, Outcome, Session, SessionEvent, Shelf, Toasts};

pub struct Blocked {
    ids: Arc<HashSet<String>>,
    session: Entity<Session>,
    io: Io,
    task: Option<Task<()>>,
}

impl Blocked {
    pub fn new(session: Entity<Session>, io: Io, cx: &mut Context<Self>) -> Self {
        cx.subscribe(&session, |this: &mut Self, _, event, cx| match event {
            SessionEvent::SignedIn | SessionEvent::Reconnected => this.read(cx),
            SessionEvent::SignedOut => {
                this.task = None;
                this.keep(Vec::new(), cx);
            }
            SessionEvent::WentOffline | SessionEvent::LocalChanged => {}
        })
        .detach();
        Self {
            ids: Arc::default(),
            session,
            io,
            task: None,
        }
    }

    fn api(&self, cx: &Context<Self>) -> Option<Arc<dyn BlockedArtists>> {
        self.session
            .read(cx)
            .features_of(Shelf::Streaming)
            .get::<dyn BlockedArtists>()
    }

    /// Whether the signed-in server keeps a list, so the app offers to block an artist.
    pub fn available(&self, cx: &gpui::App) -> bool {
        self.session
            .read(cx)
            .features_of(Shelf::Streaming)
            .has::<dyn BlockedArtists>()
    }

    /// Whether the artist with the provider's `id` is blocked.
    pub fn artist(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Whether any of `artists` is blocked, which is what greys a song or an album.
    pub fn any(&self, artists: &[ArtistRef]) -> bool {
        credits(&self.ids, artists)
    }

    /// The blocked ids, for the queue to sift with.
    pub(crate) fn ids(&self) -> Arc<HashSet<String>> {
        self.ids.clone()
    }

    fn read(&mut self, cx: &mut Context<Self>) {
        let Some(api) = self.api(cx) else {
            return self.keep(Vec::new(), cx);
        };
        self.task = Some(self.io.load(
            async move { api.blocked_artists().await },
            |this: &mut Self, ids, cx| match ids {
                Ok(ids) => this.keep(ids, cx),
                Err(error) => log::warn!("blocked: cannot read the list: {error:#}"),
            },
            cx,
        ));
    }

    /// Blocks the artist `id`, or lets them play again.
    pub fn set(&mut self, id: String, blocked: bool, cx: &mut Context<Self>) {
        let Some(api) = self.api(cx) else {
            return;
        };
        self.task = Some(self.io.load(
            async move { api.set_artist_blocked(&id, blocked).await },
            |this: &mut Self, ids, cx| match ids {
                Ok(ids) => this.keep(ids, cx),
                Err(error) => {
                    log::warn!("blocked: cannot change the list: {error:#}");
                    Toasts::show(Outcome::Failed, "toast-block-failed", cx);
                }
            },
            cx,
        ));
    }

    fn keep(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        let ids: HashSet<String> = ids.into_iter().collect();
        if *self.ids == ids {
            return;
        }
        self.ids = Arc::new(ids);
        cx.notify();
    }
}

fn credits(blocked: &HashSet<String>, artists: &[ArtistRef]) -> bool {
    !blocked.is_empty()
        && artists
            .iter()
            .filter_map(|artist| artist.id.as_ref())
            .any(|id| blocked.contains(id.as_str()))
}

/// Whether `track` credits a blocked artist.
pub(crate) fn skips(blocked: &HashSet<String>, track: &Track) -> bool {
    credits(blocked, &track.artist_refs)
}
