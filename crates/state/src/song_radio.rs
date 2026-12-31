use gpui::{Context, Entity, Task};
use music::features::SoundAlikes;
use music::{Track, TrackId};
use tokio::task::AbortHandle;

use crate::{Io, Origin, Session, SessionEvent, Shelf, join};

/// How many songs like its seed a song's radio page asks for.
const LENGTH: usize = 50;

/// The radio page of a song: the song itself, then the songs its provider says sound like it.
pub struct SongRadio {
    id: Option<TrackId>,
    /// The seed first, then the songs like it. Empty until they are read.
    tracks: Vec<Track>,
    loading: bool,
    error: Option<String>,
    session: Entity<Session>,
    io: Io,
    task: Option<Task<()>>,
    request: Option<AbortHandle>,
}

impl SongRadio {
    pub fn new(session: Entity<Session>, io: Io, cx: &mut Context<Self>) -> Self {
        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::SignedIn => this.refresh(cx),
            SessionEvent::SignedOut => {
                this.clear();
                cx.notify();
            }
            SessionEvent::Reconnected | SessionEvent::WentOffline | SessionEvent::LocalChanged => {}
        })
        .detach();
        Self {
            id: None,
            tracks: Vec::new(),
            loading: false,
            error: None,
            session,
            io,
            task: None,
            request: None,
        }
    }

    /// The song the radio grows from, once the page is read.
    pub fn seed(&self) -> Option<&Track> {
        self.tracks.first()
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Where a queue started from the page came from, which is the radio of its seed.
    pub fn origin(&self) -> Option<Origin> {
        let seed = self.seed()?;
        Some(Origin::radio(self.id.as_ref()?).named(seed.name.clone()))
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Opens the radio of the song `id`, unless the page already shows it or is reading it.
    pub fn open(&mut self, id: &TrackId, cx: &mut Context<Self>) {
        if self.id.as_ref() == Some(id) && (self.loading || !self.tracks.is_empty()) {
            return;
        }
        self.clear();
        self.id = Some(id.clone());
        self.load(cx);
    }

    /// Drops the songs and asks the provider for them again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.id.clone() else {
            return;
        };
        self.clear();
        self.id = Some(id);
        self.load(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Some(id) = self.id.clone() else {
            return;
        };
        let session = self.session.read(cx);
        let shelf = Shelf::of_track(&id);
        // a page opened before the account is back in is read once it is
        let (TrackId::Provider(seed), Some(client), Some(alikes)) = (
            id,
            session.client_of(shelf),
            session.features_of(shelf).get::<dyn SoundAlikes>(),
        ) else {
            return;
        };

        self.loading = true;
        let request = self.io.spawn(async move {
            let (track, alike) =
                tokio::join!(client.track(&seed), alikes.sound_alikes(&seed, LENGTH));
            let mut tracks = vec![track?];
            tracks.extend(alike?);
            Ok(tracks)
        });
        self.request = Some(request.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            let loaded = join(request).await;
            this.update(cx, |this, cx| {
                this.loading = false;
                this.request = None;
                match crate::settled(loaded, cx) {
                    Ok(tracks) => this.tracks = tracks,
                    Err(reason) => this.error = Some(reason),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn clear(&mut self) {
        if let Some(request) = self.request.take() {
            request.abort();
        }
        self.task = None;
        self.id = None;
        self.tracks = Vec::new();
        self.loading = false;
        self.error = None;
    }
}
